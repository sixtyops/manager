"""Check that hosted build workflows keep runner and permission scope narrow."""

from pathlib import Path
import re


WORKFLOW = Path(__file__).resolve().parents[1] / ".github/workflows/build-provenance.yml"
SOURCE = WORKFLOW.read_text()


def test_build_provenance_uses_only_github_hosted_runner_and_required_permissions():
    header, jobs = SOURCE.split("jobs:\n", 1)
    assert re.findall(r"^permissions: (.+)$", header, re.M) == ["{}"]
    verify, build = jobs.removeprefix("  verify:\n").split("  build:\n", 1)
    assert re.findall(r"^  (\w+):$", jobs, re.M) == ["verify", "build"]
    assert "self-hosted" not in SOURCE

    for job, expected_permissions in (
        (verify, {"contents": "read"}),
        (build, {
            "contents": "read",
            "packages": "write",
            "id-token": "write",
            "attestations": "write",
        }),
    ):
        assert re.findall(r"^    runs-on: (.+)$", job, re.M) == ["ubuntu-latest"]
        permissions = re.search(r"^    permissions:\n((?:^      .+\n)+)", job, re.M)
        assert permissions is not None
        actual_permissions = dict(
            line.strip().split(": ", 1) for line in permissions[1].splitlines()
        )
        assert actual_permissions == expected_permissions


WORKFLOWS = Path(__file__).parents[1] / ".github/workflows"
BENCH_LABEL = "sixtyops-manager-dev-bench"


def test_only_dev_bench_targets_the_dedicated_runner():
    targets = []
    for path in WORKFLOWS.glob("*.yml"):
        if BENCH_LABEL in path.read_text(encoding="utf-8"):
            targets.append(path.name)
    assert targets == ["dev-bench.yml"]


def test_self_hosted_jobs_do_not_run_for_pull_requests():
    for path in WORKFLOWS.glob("*.yml"):
        content = path.read_text(encoding="utf-8")
        if "self-hosted" not in content or not re.search(r"(?m)^\s+pull_request(?:_target)?:", content):
            continue
        assert not re.search(r"(?m)^\s+runs-on:.*self-hosted", content), path.name


def test_dev_bench_is_manual_only_and_uses_provenance_and_environment():
    content = (WORKFLOWS / "dev-bench.yml").read_text(encoding="utf-8")
    assert re.search(r"(?m)^on:\s*$", content)
    assert re.search(r"(?m)^  workflow_dispatch:\s*$", content)
    assert not re.search(r"(?m)^  (?:push|pull_request|schedule|workflow_call):", content)
    assert "uses: ./.github/workflows/build-provenance.yml" in content
    assert f"runs-on: [{BENCH_LABEL}]" in content
    assert "environment: dev-bench" in content


def test_dev_bench_publishes_requests_with_the_controller_tool():
    content = (WORKFLOWS / "dev-bench.yml").read_text(encoding="utf-8")
    assert "mktemp /var/spool/sixtyops-bench/.request.XXXXXX" in content
    assert "/usr/local/bin/sixtyops-bench-submit \"$request_tmp\"" in content
    assert "request.json" not in content
