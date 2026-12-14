"""Check Rust release workflow gates without running release actions."""

import os
from pathlib import Path
import re
import subprocess

import pytest
import yaml


WORKFLOW = Path(__file__).resolve().parents[1] / ".github/workflows/release.yml"
SOURCE = WORKFLOW.read_text()
JOBS = dict(re.findall(r"^  ([\w-]+):\n(.*?)(?=^  [\w-]+:|\Z)",
                       SOURCE.split("jobs:\n", 1)[1], re.M | re.S))


def script(job: str, name: str) -> str:
    step = JOBS[job].split(f"      - name: {name}\n", 1)[1]
    step = re.split(r"^      - ", step, maxsplit=1, flags=re.M)[0]
    body = step.split("        run: |\n", 1)[1]
    assert "${{" not in body
    return "\n".join(line[10:] for line in body.splitlines())


def run_script(body: str, directory: Path, **variables: str) -> subprocess.CompletedProcess:
    return subprocess.run(
        ["bash", "--noprofile", "--norc", "-e", "-o", "pipefail", "-c", body],
        cwd=directory, env={"PATH": os.defpath, **variables},
        capture_output=True, text=True, timeout=5,
    )


@pytest.mark.parametrize("tag,accepted", [
    ("v2.0.0", True), ("v2.0.0-dev1", False), ("v1.4.1", False),
    ("v2.0", False), ("v2.0.0; touch injected", False),
    ("$(touch injected)", False), ("v2.0.0\nname=bad", False),
])
def test_dispatch_accepts_only_v200(tag, accepted, tmp_path):
    result = run_script(
        script("validate-dispatch", "Validate release request"), tmp_path,
        RELEASE_REF="refs/heads/main", RELEASE_TAG=tag, RELEASE_CONFIRM="RELEASE",
        BENCH_RUN_ID="12", BENCH_ATTEMPT="1",
    )
    assert (result.returncode == 0) == accepted
    assert not (tmp_path / "injected").exists()


@pytest.mark.parametrize("ref,confirmation,accepted", [
    ("refs/heads/main", "RELEASE", True),
    ("refs/heads/main", "release", False),
    ("refs/heads/feature", "RELEASE", False),
    ("refs/tags/v2.0.0", "RELEASE", False),
])
def test_dispatch_requires_main_and_confirmation(ref, confirmation, accepted, tmp_path):
    result = run_script(
        script("validate-dispatch", "Validate release request"), tmp_path,
        RELEASE_REF=ref, RELEASE_TAG="v2.0.0", RELEASE_CONFIRM=confirmation,
        BENCH_RUN_ID="12", BENCH_ATTEMPT="1",
    )
    assert (result.returncode == 0) == accepted


def test_release_verifier_waits_for_dispatch_and_remains_pinned():
    workflow = yaml.load(SOURCE, Loader=yaml.BaseLoader)
    verify = workflow["jobs"]["verify-release-bench"]
    assert verify["needs"] == ["validate-dispatch"]
    assert verify["runs-on"] == "ubuntu-latest"
    assert verify["permissions"] == {"contents": "read", "actions": "read"}
    assert "scripts/verify_release_bench.py" in verify["steps"][-1]["run"]


def test_workflow_tests_builds_and_attests_rust_binary():
    workflow = yaml.load(SOURCE, Loader=yaml.BaseLoader)
    test_job = workflow["jobs"]["test"]
    assert "cargo fmt --all -- --check" in SOURCE
    assert "cargo clippy --workspace --all-targets --all-features --locked" in SOURCE
    assert "cargo test --workspace --all-features --locked" in SOURCE
    assert "cargo build --release --locked --bin sixtyops-manager" in SOURCE
    assert "x86_64-unknown-linux-musl" in SOURCE
    release_steps = workflow["jobs"]["release"]["steps"]
    assert any(step.get("uses") == "actions/attest-build-provenance@v2" for step in release_steps)
    assert any(step.get("uses") == "softprops/action-gh-release@v2" for step in release_steps)
    assert "upload-artifact@v4" in str(test_job)
    assert "check_release_instance.py" not in SOURCE
    assert "pytest -v" not in SOURCE
    assert "readonly-tests.txt" not in SOURCE


def test_release_preserves_signature_bench_and_image_publication_gates():
    workflow = yaml.load(SOURCE, Loader=yaml.BaseLoader)
    assert set(workflow["on"]) == {"workflow_dispatch"}
    release = workflow["jobs"]["release"]
    docker = workflow["jobs"]["docker-push"]
    assert "verify-release-bench" in release["needs"]
    assert "verify-release-bench" in docker["needs"]
    assert "needs.verify-release-bench.outputs.digest" in docker["steps"][-1]["run"]
    assert "ghcr.io/sixtyops/manager:latest" in docker["steps"][-1]["run"]
    assert "Verify signed release tag" in JOBS["test"]
    assert "continue-on-error" not in SOURCE
