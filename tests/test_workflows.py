"""Check that hosted build workflows keep runner and permission scope narrow."""

from pathlib import Path
import re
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
