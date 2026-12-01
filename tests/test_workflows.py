from pathlib import Path

import yaml


WORKFLOWS = Path(__file__).resolve().parents[1] / ".github" / "workflows"
BENCH_LABEL = "sixtyops-manager-dev-bench"


def _uses_self_hosted(job):
    labels = job.get("runs-on", [])
    if isinstance(labels, str):
        labels = [labels]
    return any(str(label).lower() == "self-hosted" for label in labels)


def _workflow_files():
    for path in sorted(WORKFLOWS.glob("*.yml")):
        yield path, yaml.load(path.read_text(), Loader=yaml.BaseLoader)


def test_self_hosted_jobs_use_the_dedicated_dev_bench_label():
    for path, workflow in _workflow_files():
        for name, job in workflow.get("jobs", {}).items():
            if _uses_self_hosted(job):
                labels = job.get("runs-on", [])
                if isinstance(labels, str):
                    labels = [labels]
                assert BENCH_LABEL in labels, f"{path.name}:{name} targets self-hosted without {BENCH_LABEL}"


def test_self_hosted_workflows_do_not_run_on_pull_requests():
    for path, workflow in _workflow_files():
        if any(_uses_self_hosted(job) for job in workflow.get("jobs", {}).values()):
            triggers = workflow.get("on", {})
            if isinstance(triggers, str):
                triggers = [triggers]
            else:
                triggers = triggers.keys()
            assert "pull_request" not in triggers, f"{path.name} has a self-hosted pull_request trigger"
            assert "pull_request_target" not in triggers, f"{path.name} has a self-hosted pull_request_target trigger"


def test_dev_bench_requires_manual_dispatch_with_exact_sha_input():
    workflow = yaml.load((WORKFLOWS / "dev-bench.yml").read_text(), Loader=yaml.BaseLoader)
    assert set(workflow["on"]) == {"workflow_dispatch"}
    sha = workflow["on"]["workflow_dispatch"]["inputs"]["sha"]
    assert sha["required"] == "true"
    assert sha["type"] == "string"
