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
