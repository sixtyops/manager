from pathlib import Path

import yaml


WORKFLOWS = Path(__file__).resolve().parents[1] / ".github" / "workflows"
DEV_BENCH_RUNNER = ["self-hosted", "sixtyops-manager-dev-bench"]
DEV_RUNNER_WORKFLOWS = {"dev-bench.yml", "dev-hardware.yml", "dev-sso.yml"}


def _workflow_files():
    for path in sorted(WORKFLOWS.glob("*.yml")):
        yield path, yaml.load(path.read_text(), Loader=yaml.BaseLoader)


def _uses_self_hosted(job):
    labels = job.get("runs-on", [])
    if isinstance(labels, str):
        labels = [labels]
    return any(str(label).lower() == "self-hosted" for label in labels)


def test_workflows_with_self_hosted_jobs_do_not_run_on_pull_requests():
    for path, workflow in _workflow_files():
        if any(_uses_self_hosted(job) for job in workflow.get("jobs", {}).values()):
            triggers = workflow.get("on", {})
            if isinstance(triggers, str):
                triggers = [triggers]
            else:
                triggers = triggers.keys()
            assert "pull_request" not in triggers, f"{path.name} has a self-hosted pull_request trigger"
            assert "pull_request_target" not in triggers, f"{path.name} has a self-hosted pull_request_target trigger"


def test_dev_runner_workflows_use_only_the_dedicated_runner():
    for name in DEV_RUNNER_WORKFLOWS:
        workflow = yaml.load((WORKFLOWS / name).read_text(), Loader=yaml.BaseLoader)
        assert workflow["jobs"], f"{name} has no jobs"
        for job_name, job in workflow["jobs"].items():
            labels = job.get("runs-on", [])
            if isinstance(labels, str):
                labels = [labels]
            assert labels == DEV_BENCH_RUNNER, f"{name}:{job_name} must use only {DEV_BENCH_RUNNER}"
