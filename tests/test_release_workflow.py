"""Check release inputs with local shell fragments. No release actions run."""

import os
from pathlib import Path
import re
import subprocess

import yaml

import pytest


WORKFLOW = Path(__file__).resolve().parents[1] / ".github/workflows/release.yml"
SOURCE = WORKFLOW.read_text()
JOBS = dict(re.findall(r"^  ([\w-]+):\n(.*?)(?=^  [\w-]+:|\Z)",
                       SOURCE.split("jobs:\n", 1)[1], re.M | re.S))


def script(job: str, name: str, substitutions: dict[str, str] | None = None) -> str:
    """Extract one named shell step and reject template expansion before execution."""
    step = JOBS[job].split(f"      - name: {name}\n", 1)[1]
    step = re.split(r"^      - ", step, maxsplit=1, flags=re.M)[0]
    body = step.split("        run: |\n", 1)[1]
    for expression, value in (substitutions or {}).items():
        body = body.replace(expression, value)
    assert "${{" not in body
    return "\n".join(line[10:] for line in body.splitlines())


def run_script(body: str, directory: Path, **variables: str) -> subprocess.CompletedProcess:
    # Use a small environment. Inputs enter through env, never through shell source.
    return subprocess.run(
        ["bash", "--noprofile", "--norc", "-e", "-o", "pipefail", "-c", body],
        cwd=directory, env={"PATH": os.defpath, **variables},
        capture_output=True, text=True, timeout=5,
    )


HOSTILE = [
    "", "--help", "refs/tags/v1.4.1", "main", "v1.4", "v1.4.1-dev",
    "v1.4.1-dev1-extra", "v1.4.1; touch injected", 'v1.4.1"; touch injected #',
    "$(touch injected)", "`touch injected`", "v1.4.1\nname=injected",
    "v1.4.1\r", "v1.4.1/../../main", "v1.4.1 dev1", "v１.4.1",
]


@pytest.mark.parametrize("job", ["test", "release", "docker-push"])
@pytest.mark.parametrize("event", ["workflow_dispatch", "push"])
@pytest.mark.parametrize("tag", HOSTILE)
def test_hostile_tag_is_rejected(job, event, tag, tmp_path):
    result = run_script(script(job, "Validate release tag"), tmp_path,
                        RELEASE_EVENT=event, RELEASE_TAG=tag)
    assert result.returncode == 1
    assert tag not in result.stdout if tag else True
    assert not (tmp_path / "injected").exists()


@pytest.mark.parametrize("job", ["test", "release", "docker-push"])
@pytest.mark.parametrize("event,tag,accepted", [
    ("workflow_dispatch", "v1.3.1", True),
    ("workflow_dispatch", "v1.4.1", True),
    ("workflow_dispatch", "v12.34.56", True),
    ("workflow_dispatch", "v1.3.1-dev1", True),
    ("workflow_dispatch", "v1.3.1-dev23", True),
    ("workflow_dispatch", "v1.4.1-dev5", True),
    ("workflow_dispatch", "v12.34.56-dev789", True),
    ("push", "v1.4.1-dev5", False),
    ("push", "v1.4.1", False),
    ("pull_request", "v1.4.1", False),
])
def test_supported_tags_and_events(job, event, tag, accepted, tmp_path):
    result = run_script(script(job, "Validate release tag"), tmp_path,
                        RELEASE_EVENT=event, RELEASE_TAG=tag)
    assert (result.returncode == 0) == accepted


@pytest.mark.parametrize("tag,confirmation,accepted", [
    ("v1.4.1", "RELEASE", False), ("v1.4.1", "release", False),
    ("v1.4.1-dev5", "", True), ("invalid", "RELEASE", False),
])
def test_dispatch_requires_confirmation_only_for_stable(tag, confirmation, accepted, tmp_path):
    result = run_script(script("validate-dispatch", "Validate release request"), tmp_path,
                        RELEASE_REF="refs/heads/main", RELEASE_CONFIRM=confirmation, RELEASE_TAG=tag,
                        BENCH_RUN_ID="1", BENCH_ATTEMPT="1")
    assert (result.returncode == 0) == accepted


def test_stable_dispatch_is_blocked_until_source_binding_exists(tmp_path):
    result = run_script(script("validate-dispatch", "Validate release request"), tmp_path,
                        RELEASE_REF="refs/heads/main", RELEASE_TAG="v1.4.1",
                        BENCH_RUN_ID="1", BENCH_ATTEMPT="1")
    assert result.returncode == 1
    assert result.stdout.strip() == (
        "::error::Stable releases are blocked until a supported source-binding path exists."
    )
    assert not (tmp_path / "injected").exists()


@pytest.mark.parametrize("ref,accepted", [
    ("refs/heads/main", True),
    ("refs/heads/feature", False),
    ("refs/tags/v1.4.1", False),
])
def test_dispatch_runs_only_from_main(ref, accepted, tmp_path):
    result = run_script(script("validate-dispatch", "Validate release request"), tmp_path,
                        RELEASE_REF=ref, RELEASE_TAG="v1.4.1-dev5",
                        BENCH_RUN_ID="1", BENCH_ATTEMPT="1")
    assert (result.returncode == 0) == accepted
    if not accepted:
        assert result.stdout.strip() == "::error::Release runs only from main."


def test_release_verifier_waits_for_dispatch_ref_validation():
    workflow = yaml.load(SOURCE, Loader=yaml.BaseLoader)
    assert workflow["jobs"]["verify-release-bench"]["needs"] == ["validate-dispatch"]


def test_validation_precedes_every_checkout_and_shell_has_no_templates():
    assert "confirm:" in SOURCE
    assert "RELEASE_TAG: ${{ github.event_name == 'workflow_dispatch' && inputs.tag || github.ref_name }}" in SOURCE
    for job in ("test", "release", "docker-push"):
        steps = JOBS[job].split("    steps:\n", 1)[1]
        assert steps.startswith("      - name: Validate release tag\n")
        assert steps.count("uses: actions/checkout@v4") == 1
        assert "ref: refs/tags/${{ env.RELEASE_TAG }}" in steps
        assert "continue-on-error" not in steps
    for name, body in re.findall(r"^      - name: ([^\n]+)\n(?:(?!^      - ).*\n)*?        run: \|\n((?:^          .*\n|^\n)*)", SOURCE, re.M):
        if name != "Promote verified image digest":
            assert "${{" not in body


def test_trusted_verifier_job_is_hosted_read_only_and_pinned():
    workflow = yaml.load(SOURCE, Loader=yaml.BaseLoader)
    verify = workflow["jobs"]["verify-release-bench"]
    assert verify["runs-on"] == "ubuntu-latest"
    assert verify["permissions"] == {"contents": "read", "actions": "read"}
    checkout = next(step for step in verify["steps"] if step.get("uses") == "actions/checkout@v4")
    assert checkout["with"]["ref"] == "${{ vars.RELEASE_VERIFIER_SHA }}"
    validate = verify["steps"][0]
    assert validate["env"]["VERIFIER_SHA"] == "${{ vars.RELEASE_VERIFIER_SHA }}"
    assert "^[0-9a-fA-F]{40}$" in validate["run"]
    assert "::error::" in validate["run"]
    verify_step = verify["steps"][-1]["run"]
    assert "scripts/verify_release_bench.py" in verify_step
    assert "release/approved-bench.json" in verify_step
    assert "verify-release-bench" in workflow["jobs"]["release"]["needs"]
    assert "verify-release-bench" in workflow["jobs"]["docker-push"]["needs"]


def test_job_and_permission_gates_are_retained():
    assert "    if: github.event_name == 'workflow_dispatch'" in JOBS["validate-dispatch"]
    assert "    needs: [validate-dispatch]" in JOBS["test"]
    assert "    if: always() && (needs.validate-dispatch.result == 'success' || needs.validate-dispatch.result == 'skipped')" in JOBS["test"]
    assert "    needs: [test, verify-release-bench]" in JOBS["release"]
    assert "needs.verify-release-bench.result == 'success'" in JOBS["release"]
    assert "    permissions:\n      contents: write\n" in JOBS["release"]
    assert "    needs: [release, verify-release-bench]" in JOBS["docker-push"]
    assert "needs.verify-release-bench.result == 'success'" in JOBS["docker-push"]
    assert "    permissions:\n      contents: read\n      packages: write\n" in JOBS["docker-push"]
    steps = JOBS["release"]
    assert steps.index("Verify release tag is signed") < steps.index("Determine release type") < steps.index("Create GitHub Release")
    assert "continue-on-error" not in steps
    assert "fetch-depth: 0" in steps


@pytest.mark.parametrize("tag,verify_status,expected", [
    ("v1.3.1-dev23", "1", 0),
    ("v1.4.1", "0", 0), ("v1.4.1", "1", 1),
    ("v1.4.1-dev5", "0", 0), ("v1.4.1-dev5", "1", 1),
])
def test_signing_gate_fails_closed_with_mock_commands(tag, verify_status, expected, tmp_path):
    # These fixed local stubs cannot fetch tags, import keys, or publish artifacts.
    commands = tmp_path / "bin"
    commands.mkdir()
    for name, body in {
        "git": 'printf "%s\\n" "$*" >> "$CALL_LOG"\nif [ "$1" = "fetch" ]; then exit 0; fi\nexit "$VERIFY_STATUS"\n',
        "gpg": 'printf "gpg\\n" >> "$CALL_LOG"\n',
        "mktemp": 'mkdir "$KEY_DIR"\nprintf "%s\\n" "$KEY_DIR"\n',
    }.items():
        path = commands / name
        path.write_text("#!/bin/sh\n" + body)
        path.chmod(0o700)
    log = tmp_path / "calls"
    result = run_script(script("release", "Verify release tag is signed by a trusted key"),
                        tmp_path, PATH=f"{commands}:{os.defpath}", RELEASE_TAG=tag,
                        VERIFY_STATUS=verify_status, CALL_LOG=str(log),
                        KEY_DIR=str(tmp_path / "keys"))
    assert result.returncode == expected
    if tag.startswith("v1.3."):
        assert not log.exists()
    else:
        assert log.read_text().splitlines() == [
            f"fetch origin --force refs/tags/{tag}:refs/tags/{tag}",
            "gpg", f"-c gpg.format=openpgp verify-tag {tag}",
        ]


@pytest.mark.parametrize("event,tag,prerelease,name,floating", [
    ("workflow_dispatch", "v1.4.1", "false", "v1.4.1", "latest"),
    ("workflow_dispatch", "v1.4.1-dev5", "true", "v1.4.1-dev5 (dev)", "dev"),
])
def test_release_and_image_outputs(event, tag, prerelease, name, floating, tmp_path):
    output = tmp_path / "output"
    variables = dict(RELEASE_EVENT=event, RELEASE_TAG=tag, GITHUB_OUTPUT=str(output))
    assert run_script(script("release", "Determine release type"), tmp_path, **variables).returncode == 0
    assert output.read_text() == f"is_prerelease={prerelease}\ntag={tag}\nname={name}\n"
    output.write_text("")
    assert run_script(script("docker-push", "Determine image tags"), tmp_path, **variables).returncode == 0
    assert output.read_text() == f"tags=ghcr.io/sixtyops/manager:{tag},ghcr.io/sixtyops/manager:{floating}\n"
    assert "body_path: ${{ steps.meta.outputs.is_prerelease == 'true' && '/tmp/release-notes.md' || '' }}" in SOURCE
    assert "generate_release_notes: ${{ steps.meta.outputs.is_prerelease == 'false' }}" in SOURCE


def test_release_publication_is_dispatch_only_and_promotes_verified_digest():
    workflow = yaml.load(SOURCE, Loader=yaml.BaseLoader)
    assert set(workflow["on"]) == {"workflow_dispatch"}
    assert "push" not in workflow["on"]
    assert "prerelease: ${{ steps.meta.outputs.is_prerelease }}" in SOURCE
    verify = workflow["jobs"]["verify-release-bench"]
    assert verify["outputs"]["digest"] == "${{ steps.verify.outputs.digest }}"
    promotion = JOBS["docker-push"]
    assert "needs.verify-release-bench.outputs.digest" in promotion
    assert 'docker buildx imagetools create "${TAG_ARGS[@]}" "$SOURCE"' in promotion
    assert "docker/build-push-action" not in promotion


def test_promotion_passes_each_tag_to_verified_digest(tmp_path):
    commands = tmp_path / "bin"
    commands.mkdir()
    docker = commands / "docker"
    docker.write_text("#!/bin/sh\nprintf '%s\\n' \"$@\" > \"$CALL_LOG\"\n")
    docker.chmod(0o700)
    log = tmp_path / "calls"
    body = script(
        "docker-push", "Promote verified image digest",
        {
            "${{ needs.verify-release-bench.outputs.digest }}": "sha256:abc123",
            "${{ steps.tags.outputs.tags }}": (
                "ghcr.io/sixtyops/manager:v1.4.1-dev5,"
                "ghcr.io/sixtyops/manager:dev"
            ),
        },
    )
    result = run_script(body, tmp_path, PATH=f"{commands}:{os.defpath}", CALL_LOG=str(log))
    assert result.returncode == 0, result.stderr
    assert log.read_text().splitlines() == [
        "buildx", "imagetools", "create",
        "--tag", "ghcr.io/sixtyops/manager:v1.4.1-dev5",
        "--tag", "ghcr.io/sixtyops/manager:dev",
        "ghcr.io/sixtyops/manager@sha256:abc123",
    ]
