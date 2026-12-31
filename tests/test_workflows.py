"""Check that hosted build workflows keep runner and permission scope narrow."""

import json
import importlib.util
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


@pytest.mark.parametrize(("tag", "accepted"), [
    ("v2.0.0", True), ("v2.0.0-dev1", True), ("v1.4.1-dev10", True),
    ("v2.0.1", False), ("v1.4.1", False), ("v2.0.0-dev", False), ("v2.0.0-rc1", False),
    ("v2.0.0\n", False), ("xv2.0.0", False), ("v2.0.0x", False), ("v2x0x0", False),
    ("2.0.0", False), ("latest", False), ("", False),
])
def test_build_provenance_accepts_only_supported_source_tags(tag, accepted):
    steps = yaml.load(SOURCE, Loader=yaml.BaseLoader)["jobs"]["verify"]["steps"]
    step = next(step for step in steps if step.get("name") == "Validate tag input")
    result = subprocess.run(["bash", "-c", step["run"]], env={**os.environ, "TAG": tag},
                            capture_output=True, text=True, check=False)
    assert (result.returncode == 0) is accepted, result.stdout + result.stderr


def test_release_verifier_precedes_publication():
    source = (WORKFLOWS / "release.yml").read_text(encoding="utf-8")
    workflow = yaml.load(source, Loader=yaml.BaseLoader)
    verify = workflow["jobs"]["verify-release-bench"]
    assert verify["runs-on"] == "ubuntu-latest"
    assert verify["permissions"] == {"contents": "read", "actions": "read"}
    checkout = next(step for step in verify["steps"] if step.get("uses") == "actions/checkout@v4")
    assert checkout["with"]["ref"] == "${{ vars.RELEASE_VERIFIER_SHA }}"
    validate = verify["steps"][0]
    assert validate["env"]["VERIFIER_SHA"] == "${{ vars.RELEASE_VERIFIER_SHA }}"
    assert "^[0-9a-fA-F]{40}$" in validate["run"]
    assert "::error::" in validate["run"]
    evidence = verify["steps"][-1]["run"]
    assert "scripts/verify_release_bench.py" in evidence
    assert "release/approved-bench.json" in evidence
    assert "verify-release-bench" in workflow["jobs"]["release"]["needs"]
    assert "verify-release-bench" in workflow["jobs"]["docker-push"]["needs"]


WORKFLOWS = Path(__file__).resolve().parents[1] / ".github/workflows"
BENCH_LABEL = "sixtyops-manager-dev-bench"
ACCEPTANCE_CONTRACT = Path(__file__).resolve().parents[1] / "dev-host/bench-controller/acceptance_contract.py"
_contract_spec = importlib.util.spec_from_file_location("acceptance_contract", ACCEPTANCE_CONTRACT)
acceptance_contract = importlib.util.module_from_spec(_contract_spec)
_contract_spec.loader.exec_module(acceptance_contract)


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
    assert _trigger_names(bench["on"]) == {"workflow_dispatch"}
    assert bench["jobs"]["build"]["permissions"] == {
        "contents": "read", "packages": "write", "id-token": "write", "attestations": "write",
    }
    assert bench["jobs"]["bench"]["permissions"] == {}
    source = (WORKFLOWS / "dev-bench.yml").read_text(encoding="utf-8")
    assert '"request_id": os.environ["REQUEST_ID"]' in source


def test_bench_signer_pin_agrees_everywhere():
    uses = _workflow(WORKFLOWS / "dev-bench.yml")["jobs"]["build"]["uses"]
    pin = re.fullmatch(
        r"sixtyops/manager/\.github/workflows/build-provenance\.yml@([0-9a-f]{40})", uses
    )
    assert pin
    controller = WORKFLOWS.parents[1] / "dev-host/bench-controller"
    source = (controller / "controller.py").read_text(encoding="utf-8")
    assert re.findall(r'^SIGNER_SHA = "([^"]+)"$', source, re.M) == [pin.group(1)]
    guide = (controller / "INSTALL.md").read_text(encoding="utf-8")
    assert re.findall(r"build-provenance\.yml@([0-9a-f]{40})", guide) == [pin.group(1)]


def test_dev_bench_uploads_only_validated_attempt_acceptance():
    workflow = _workflow(WORKFLOWS / "dev-bench.yml")
    steps = workflow["jobs"]["bench"]["steps"]
    uploads = [index for index, step in enumerate(steps) if str(step.get("uses", "")).startswith("actions/upload-artifact@")]
    assert len(uploads) == 1
    upload_index = uploads[0]
    upload = steps[upload_index]
    assert re.fullmatch(r"actions/upload-artifact@[0-9a-f]{40}", upload["uses"])
    assert upload["with"]["name"] == "bench-acceptance-${{ github.run_id }}-${{ github.run_attempt }}"
    validation_index = next(index for index, step in enumerate(steps)
                            if step.get("name") == "Validate bench acceptance evidence")
    # The controller publishes acceptance before the result, so waiting for the result covers both.
    wait_index = next(index for index, step in enumerate(steps)
                      if step.get("name") == "Wait for and report offline memory measurements")
    assert wait_index < validation_index < upload_index
    assert not any("if" in step or "continue-on-error" in step for step in steps)
    validation = steps[validation_index]
    # The runner user must not be able to read /root.
    assert "Path('/usr/local/libexec/acceptance_contract.py')" in validation["run"]
    assert "/root" not in validation["run"]
    assert "module.validate(raw)" in validation["run"]
    assert "EXPECTED_REQUEST_ID" in validation["run"]
    assert validation["env"]["EXPECTED_SHA"] == "${{ needs.build.outputs.sha }}"
    assert validation["env"]["EXPECTED_DIGEST"] == "${{ needs.build.outputs.digest }}"
    comparisons = re.findall(
        r"record\['([^']+)'\] != os\.environ\['(EXPECTED_[A-Z]+)'\]",
        validation["run"],
    )
    expected_fields = {
        env.removeprefix("EXPECTED_").lower()
        for env in ("EXPECTED_SHA", "EXPECTED_DIGEST")
    }
    required_fields = set(acceptance_contract.REQUIRED_FIELDS)
    assert dict(comparisons) == {
        field: f"EXPECTED_{field.upper()}"
        for field in expected_fields
        if field in required_fields
    }
    assert validation["run"].count("not 0 <= time.time() -") == 2
    assert "40 * 60" in validation["run"]
    assert upload["with"]["if-no-files-found"] == "error"
    assert all("checkout" not in str(step.get("uses", "")).lower() for step in steps)
    assert all("run:" not in str(step) or "candidate" not in str(step["run"]).lower() for step in steps)


@pytest.mark.parametrize("defect", [
    None, "request_id", "sha", "digest", "writable", "hardlink", "symlink", "fifo",
    "oversized", "directory", "directory_symlink", "owner", "row_type", "missing_field",
    "measurement", "extra_field", "peak", "duplicate_key",
])
def test_dev_bench_reports_only_trusted_offline_memory_results(tmp_path, defect):
    workflow = _workflow(WORKFLOWS / "dev-bench.yml")
    step = next(step for step in workflow["jobs"]["bench"]["steps"]
                if step.get("name") == "Wait for and report offline memory measurements")
    assert step["env"]["EXPECTED_SHA"] == "${{ needs.build.outputs.sha }}"
    assert step["env"]["EXPECTED_DIGEST"] == "${{ needs.build.outputs.digest }}"
    assert step["env"]["EXPECTED_REQUEST_ID"] == "${{ github.run_id }}-${{ github.run_attempt }}"

    identity = {"request_id": "123456-1", "sha": "b" * 40, "digest": "sha256:" + "a" * 64}
    result = dict(identity)
    for count in (100, 200):
        result[f"memory_{count}"] = {
            "cgroup_peak_bytes": count * 1024,
            "host_rss_kib": {"baseline": 15, "final": 20, "sampled_max": 22, "high_water": 24},
        }
    if defect in identity:
        result[defect] = "wrong"
    row = result["memory_200"]
    if defect == "row_type":
        result["memory_200"] = []
    elif defect == "missing_field":
        del row["host_rss_kib"]["high_water"]
    elif defect == "measurement":
        row["host_rss_kib"]["final"] = float("nan")
    elif defect == "extra_field":
        result["memory_100"]["extra"] = 1
    elif defect == "peak":
        row["cgroup_peak_bytes"] = 1024 ** 3 + 1

    marker = tmp_path / "bench-request-published"
    marker.touch()
    os.utime(marker, (1, 1))
    spool = tmp_path / "spool"
    spool.mkdir()
    spool.chmod(0o1730)
    results = spool / "results"
    results.mkdir()
    results.chmod(0o750)
    result_path = results / f"{identity['request_id']}.result.json"
    payload = json.dumps(result)
    if defect == "duplicate_key":
        payload = payload.replace('"baseline": 15', '"baseline": 15, "baseline": 15')
    if defect == "fifo":
        os.mkfifo(result_path, mode=0o640)
    else:
        result_path.write_text(" " * 8193 if defect == "oversized" else payload)
    result_path.chmod(0o660 if defect == "writable" else 0o640)
    if defect == "hardlink":
        os.link(result_path, tmp_path / "extra-link")
    elif defect == "symlink":
        target = result_path.rename(tmp_path / "target")
        result_path.symlink_to(target)
    elif defect == "directory":
        results.chmod(0o770)
    elif defect == "directory_symlink":
        target = results.rename(tmp_path / "target-dir")
        results.symlink_to(target, target_is_directory=True)
    summary = tmp_path / "summary.md"
    env = {**os.environ, "RUNNER_TEMP": str(tmp_path), "GITHUB_STEP_SUMMARY": str(summary),
           **{f"EXPECTED_{key.upper()}": value for key, value in identity.items()}}
    source = step["run"].replace("Path('/var/spool/sixtyops-bench')", f"Path({str(spool)!r})")
    source = source.replace("reversed(SPOOL.parents)", "()")
    source = source.replace("OWNER = 0", f"OWNER = {os.getuid()}")
    if defect == "owner":
        source = source.replace("info.st_uid != OWNER or info.st_gid", "info.st_uid != OWNER + 1 or info.st_gid")
    completed = subprocess.run(["bash", "-e", "-c", source], env=env,
                               capture_output=True, text=True, timeout=5)

    if defect:
        assert completed.returncode != 0
        assert "Cannot read controller result" in completed.stderr
        assert not summary.exists()
    else:
        assert completed.returncode == 0, completed.stderr
        report = summary.read_text()
        assert "| 100 | 102400 | 15 | 20 | 22 | 24 |" in report
        assert "| 200 | 204800 | 15 | 20 | 22 | 24 |" in report
        assert all(label not in report for label in ("Bench:", "PASS", "integration", "health", "version"))


def _trigger_names(triggers):
    return {triggers} if isinstance(triggers, str) else set(triggers)


def _assert_no_pr_self_hosted_jobs():
    for path in _workflow_files():
        workflow = _workflow(path)
        trigger_names = _trigger_names(workflow.get("on", {}))
        if not trigger_names.intersection({"pull_request", "pull_request_target"}):
            continue
        for job_name, job in workflow.get("jobs", {}).items():
            labels = list(_values(job.get("runs-on", [])))
            assert "self-hosted" not in labels, f"{path.name}:{job_name}"


def test_self_hosted_runner_jobs_do_not_accept_pull_requests():
    _assert_no_pr_self_hosted_jobs()


@pytest.mark.parametrize("trigger", [
    "on: pull_request", "on: pull_request_target", "on: [pull_request]",
    "on:\n  pull_request_target:",
])
def test_workflow_guard_parses_yaml_extension_and_trigger_forms(tmp_path, monkeypatch, trigger):
    workflow = tmp_path / "hosted.yaml"
    workflow.write_text(f"{trigger}\njobs:\n  bench:\n    runs-on: [self-hosted, lab]\n", encoding="utf-8")
    monkeypatch.setattr(sys.modules[__name__], "WORKFLOWS", tmp_path)
    assert _workflow_files() == [workflow]
    with pytest.raises(AssertionError, match="hosted.yaml:bench"):
        _assert_no_pr_self_hosted_jobs()


@pytest.mark.parametrize("result", ["success", "skipped", "failure", "cancelled", ""])
def test_rust_summary_gate_requires_every_job_to_pass(result):
    workflow = _workflow(WORKFLOWS / "ci-rust.yml")
    gate = workflow["jobs"]["rust"]
    assert gate["if"] == "always()"
    assert set(gate["needs"]) == {"changes", "python-tests", "web-checks", "rust-test", "rust-acceptance"}
    step = gate["steps"][0]
    assert set(step["env"].values()) == {
        "${{ needs." + job + ".result }}" for job in gate["needs"]
    }
    for name in step["env"]:
        env = dict.fromkeys(step["env"], "success")
        env[name] = result
        completed = subprocess.run(["bash", "-e", "-c", step["run"]], env={**os.environ, **env},
                                   capture_output=True, text=True, timeout=5)
        assert (completed.returncode == 0) == (result in {"success", "skipped"})


def test_merge_queue_triggers_required_checks():
    for name in ("ci-rust", "lint", "ui-browser-gate", "real-target-bench"):
        assert "merge_group" in _workflow(WORKFLOWS / f"{name}.yml")["on"]
