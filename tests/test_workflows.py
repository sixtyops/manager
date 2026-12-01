"""Check that hosted build workflows keep runner and permission scope narrow."""

from pathlib import Path
import re


WORKFLOW = Path(__file__).resolve().parents[1] / ".github/workflows/build-provenance.yml"
SOURCE = WORKFLOW.read_text()


def test_build_provenance_uses_only_github_hosted_runner_and_required_permissions():
    jobs = SOURCE.split("jobs:\n", 1)[1]
    runners = re.findall(r"^\s+runs-on:\s*(.+)$", jobs, re.M)
    assert runners == ["ubuntu-latest"]
    assert "self-hosted" not in SOURCE
    assert "permissions:\n  contents: read\n  packages: write\n  id-token: write\n  attestations: write\n" in SOURCE
