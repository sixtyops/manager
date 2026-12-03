"""Check that hosted build workflows keep runner and permission scope narrow."""

import json
import os
from pathlib import Path
import re
import subprocess
import sys
import yaml
import pytest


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


WORKFLOWS = Path(__file__).resolve().parents[1] / ".github/workflows"
BENCH_LABEL = "sixtyops-manager-dev-bench"


def _workflow_files():
    return sorted(path for ext in ("*.yml", "*.yaml") for path in WORKFLOWS.glob(ext))


def _workflow(path):
    return yaml.load(path.read_text(encoding="utf-8"), Loader=yaml.BaseLoader)


def _values(value):
    if isinstance(value, dict):
        for key, nested in value.items():
            yield key
            yield from _values(nested)
    elif isinstance(value, list):
        for nested in value:
            yield from _values(nested)
    else:
        yield value


def test_only_manual_dev_bench_uses_the_dedicated_runner():
    matches = []
    for path in _workflow_files():
        workflow = _workflow(path)
        for job in workflow.get("jobs", {}).values():
            labels = list(_values(job.get("runs-on", [])))
            if BENCH_LABEL in labels:
                matches.append(path.name)
    assert matches == ["dev-bench.yml"]
    bench = _workflow(WORKFLOWS / "dev-bench.yml")
    assert set(bench["on"]) == {"workflow_dispatch"}
    assert bench["jobs"]["build"]["uses"].endswith("@58461f30890142ea3d2da2b45cf2dfba670f7346")
    assert bench["jobs"]["build"]["permissions"] == {
        "contents": "read", "packages": "write", "id-token": "write", "attestations": "write",
    }
    assert bench["jobs"]["bench"]["permissions"] == {}
    source = (WORKFLOWS / "dev-bench.yml").read_text(encoding="utf-8")
    assert '"request_id": os.environ["REQUEST_ID"]' in source
    assert 'result[\'request_id\'] != os.environ[\'EXPECTED_REQUEST_ID\']' in source
    assert '${REQUEST_ID}.result.json' in source

@pytest.mark.parametrize("mismatch", [None, "request_id", "sha", "digest"])
def test_dev_bench_reports_only_matching_offline_memory_results(tmp_path, mismatch):
    workflow = _workflow(WORKFLOWS / "dev-bench.yml")
    step = workflow["jobs"]["bench"]["steps"][-1]
    assert step["env"]["EXPECTED_SHA"] == "${{ needs.build.outputs.sha }}"
    assert step["env"]["EXPECTED_DIGEST"] == "${{ needs.build.outputs.digest }}"
    assert step["env"]["EXPECTED_REQUEST_ID"] == "${{ github.run_id }}-${{ github.run_attempt }}"

    identity = {"request_id": "123456-1", "sha": "b" * 40, "digest": "sha256:" + "a" * 64}
    result = dict(identity)
    for count in (100, 200):
        result[f"memory_{count}"] = {
            "configs": count, "successful_fetches": count, "stored_snapshots": count,
            "retained_rss_mb": count // 10, "peak_rss_mb": count // 5, "allocation_growth_mb": 2,
        }
    if mismatch:
        result[mismatch] = "wrong"
    result_path = tmp_path / "result.json"
    result_path.write_text(json.dumps(result))
    summary = tmp_path / "summary.md"
    env = {**os.environ, "RESULT_FILE": str(result_path), "GITHUB_STEP_SUMMARY": str(summary),
           **{f"EXPECTED_{key.upper()}": value for key, value in identity.items()}}

    completed = subprocess.run(["bash", "-e", "-c", step["run"]], env=env, capture_output=True, text=True)

    if mismatch:
        assert completed.returncode != 0
        assert "does not match" in completed.stderr
        assert not summary.exists()
    else:
        assert completed.returncode == 0, completed.stderr
        report = summary.read_text()
        assert "| 100 | 100 | 100 | 10 | 20 | 2 |" in report
        assert "| 200 | 200 | 200 | 20 | 40 | 2 |" in report
        assert all(label not in report for label in ("Bench:", "PASS", "integration", "health", "version"))



def _assert_no_pr_self_hosted_jobs():
    for path in _workflow_files():
        workflow = _workflow(path)
        triggers = workflow.get("on", {})
        trigger_names = set(triggers) if isinstance(triggers, dict) else set(triggers)
        if not trigger_names.intersection({"pull_request", "pull_request_target"}):
            continue
        for job_name, job in workflow.get("jobs", {}).items():
            labels = list(_values(job.get("runs-on", [])))
            assert "self-hosted" not in labels, f"{path.name}:{job_name}"


def test_self_hosted_runner_jobs_do_not_accept_pull_requests():
    _assert_no_pr_self_hosted_jobs()


def test_workflow_guard_parses_yaml_extension_and_list_syntax(tmp_path, monkeypatch):
    workflow = tmp_path / "hosted.yaml"
    workflow.write_text(
        "on: [pull_request]\njobs:\n  bench:\n    runs-on:\n      - self-hosted\n      - lab\n",
        encoding="utf-8",
    )
    monkeypatch.setattr(sys.modules[__name__], "WORKFLOWS", tmp_path)
    assert _workflow_files() == [workflow]
    parsed = _workflow(workflow)
    triggers = parsed["on"]
    labels = list(_values(parsed["jobs"]["bench"]["runs-on"]))
    assert "pull_request" in triggers
    assert labels == ["self-hosted", "lab"]
    with pytest.raises(AssertionError):
        _assert_no_pr_self_hosted_jobs()
