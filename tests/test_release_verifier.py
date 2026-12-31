"""Bound reads from the release evidence ZIP."""

import zipfile
import hashlib
import io
import json
import time
from types import SimpleNamespace
from pathlib import Path
import importlib.util

import pytest

from scripts import verify_release_bench as verifier

_CONTRACT_TESTS = Path(__file__).with_name("test_acceptance_contract.py")
_CONTRACT_SPEC = importlib.util.spec_from_file_location("acceptance_contract_tests", _CONTRACT_TESTS)
_CONTRACT_TEST_MODULE = importlib.util.module_from_spec(_CONTRACT_SPEC)
_CONTRACT_SPEC.loader.exec_module(_CONTRACT_TEST_MODULE)


def valid_acceptance_record():
    record = _CONTRACT_TEST_MODULE.record.__wrapped__()
    assert set(record) == set(verifier.acceptance_contract.REQUIRED_FIELDS)
    return record


class Entry:
    filename = "bench-acceptance.json"
    file_size = 12
    compress_size = 12
    external_attr = 0o100600 << 16

    def is_dir(self):
        return False


class Member:
    def __init__(self, data):
        self.data = data
        self.read_size = None

    def __enter__(self):
        return self

    def __exit__(self, *_args):
        return False

    def read(self, size):
        self.read_size = size
        return self.data[:size]


class Archive:
    entries = [Entry()]
    member = Member(b"record")
    opened = False

    def __init__(self, _stream):
        type(self).opened = False

    def __enter__(self):
        return self

    def __exit__(self, *_args):
        return False

    def infolist(self):
        return self.entries

    def open(self, _entry):
        type(self).opened = True
        return self.member


@pytest.mark.parametrize("entries", [[], [Entry(), Entry()]])
def test_zip_member_count_fails_before_open(monkeypatch, entries):
    monkeypatch.setattr(verifier.zipfile, "ZipFile", Archive)
    Archive.entries = entries
    with pytest.raises(ValueError, match="unsafe or substituted"):
        verifier.read_acceptance_zip(b"archive")
    assert not Archive.opened


@pytest.mark.parametrize("size_field", ["file_size", "compress_size"])
def test_zip_size_fails_before_open(monkeypatch, size_field):
    monkeypatch.setattr(verifier.zipfile, "ZipFile", Archive)
    entry = Entry()
    setattr(entry, size_field, verifier.LIMIT + 1)
    Archive.entries = [entry]
    with pytest.raises(ValueError, match="unsafe or substituted"):
        verifier.read_acceptance_zip(b"archive")
    assert not Archive.opened


def test_zip_member_is_read_at_most_limit_plus_one(monkeypatch):
    monkeypatch.setattr(verifier.zipfile, "ZipFile", Archive)
    Archive.entries = [Entry()]
    Archive.member = Member(b"x" * (verifier.LIMIT + 1))
    with pytest.raises(ValueError, match="exceeds size limit"):
        verifier.read_acceptance_zip(b"archive")
    assert Archive.member.read_size == verifier.LIMIT + 1


def test_zip_link_entry_fails_before_open(monkeypatch):
    monkeypatch.setattr(verifier.zipfile, "ZipFile", Archive)
    entry = Entry()
    entry.external_attr = 0o120777 << 16
    Archive.entries = [entry]
    with pytest.raises(ValueError, match="unsafe or substituted"):
        verifier.read_acceptance_zip(b"archive")
    assert not Archive.opened


@pytest.mark.parametrize("fault, message", [
    (None, None),
    ("run", "selected workflow run or attempt mismatch"),
    ("attempt", "artifact is missing or ambiguous"),
    ("wrong_attempt", "selected workflow run or attempt mismatch"),
    ("workflow_revision", "workflow revision mismatch"),
    ("sha", "candidate SHA mismatch"),
    ("fingerprint", "suite_fingerprint mismatch"),
    ("expired", "artifact binding, expiry, or digest mismatch"),
    ("artifact_digest", "artifact binding, expiry, or digest mismatch"),
    ("source_tag", "signed source predicate does not match release tag and commit"),
    ("source", "signed source predicate does not match release tag and commit"),
    ("signer", "attestation verification failed"),
    ("missing", "missing required fields"),
    ("verdict", "verdict must be PASS"),
    ("storage", "storage verification failed"),
    ("recovery", "recovery verification failed"),
])
def test_main_binds_github_artifact_and_signed_source(monkeypatch, tmp_path, fault, message):
    run_id, attempt = 12345, 2
    candidate_sha = "a" * 40
    release_tag = "v1.2.3"
    record = valid_acceptance_record()
    record.update({
        "suite_revision": "suite", "lab_manifest": "lab",
        "request_id": f"{run_id}-{attempt}", "sha": candidate_sha,
        "completed_at": time.time(), "run_id": "controller-1",
        "digest": "sha256:" + "b" * 64,
    })
    if fault == "sha":
        record["sha"] = "f" * 40
    if fault == "fingerprint":
        record["suite_revision"] = "unapproved-suite"
    if fault == "missing":
        del record[verifier.acceptance_contract.REQUIRED_FIELDS[0]]
    elif fault == "verdict":
        record["verdict"] = "FAIL"
    elif fault == "storage":
        record["storage_verified"] = False
    elif fault == "recovery":
        record["recovery_verified"] = False
    buffer = io.BytesIO()
    with zipfile.ZipFile(buffer, "w") as archive:
        archive.writestr("bench-acceptance.json", json.dumps(record))
    raw_archive = buffer.getvalue()
    approved = {
        "suite_fingerprint": "suite", "lab_manifest_fingerprint": "lab",
        "dev_bench_workflow_revision": "c" * 40, "runner_label": "lab-runner",
        "build_signer_digest": "e" * 40,
        "dev_bench_workflow_path": ".github/workflows/dev-bench.yml",
    }
    approved_path = tmp_path / "approved.json"
    approved_path.write_text(json.dumps(approved))
    api_workflow = {"id": run_id, "run_attempt": attempt, "event": "workflow_dispatch",
                    "path": approved["dev_bench_workflow_path"],
                    "head_sha": approved["dev_bench_workflow_revision"], "conclusion": "success"}
    artifact_workflow = {"id": run_id, "head_sha": api_workflow["head_sha"]}
    if fault == "run":
        api_workflow["id"] = run_id + 1
    elif fault == "wrong_attempt":
        api_workflow["run_attempt"] = attempt + 1
    elif fault == "workflow_revision":
        api_workflow["head_sha"] = "d" * 40
    artifact = {
        "name": f"bench-acceptance-{run_id}-{attempt}", "workflow_run": artifact_workflow,
        "expired": False, "digest": "sha256:" + hashlib.sha256(raw_archive).hexdigest(),
        "archive_download_url": "https://api.github.com/archive",
    }
    if fault == "attempt":
        artifact["name"] = f"bench-acceptance-{run_id}-{attempt + 1}"
    elif fault == "expired":
        artifact["expired"] = True
    elif fault == "artifact_digest":
        artifact["digest"] = "sha256:" + "0" * 64
    monkeypatch.setenv("GH_TOKEN", "test-token")
    monkeypatch.setenv("RELEASE_TAG", release_tag)
    monkeypatch.setattr(verifier, "api", lambda path: (
        api_workflow if "/attempts/" in path and path.endswith(str(attempt)) else
        {"jobs": [{"conclusion": "success", "labels": ["lab-runner"]}]} if path.endswith("/jobs?per_page=100") else
        {"artifacts": [artifact]}
    ))
    class Response:
        def __enter__(self): return self
        def __exit__(self, *_args): return False
        def read(self, _size=-1): return raw_archive

    def urlopen(request, timeout):
        assert request.get_header("Authorization") == "Bearer test-token"
        return Response()

    monkeypatch.setattr(verifier.urllib.request, "urlopen", urlopen)
    predicate = {"tag": release_tag, "sha": candidate_sha}
    if fault == "source":
        predicate["sha"] = "d" * 40
    if fault == "source_tag":
        predicate["tag"] = "v1.2.3-dev1"
    completed = SimpleNamespace(stdout=json.dumps([{
        "verificationResult": {"statement": {"predicate": predicate}}
    }]))
    calls = []
    def run(*args, **kwargs):
        calls.append((args, kwargs))
        if fault == "signer":
            raise verifier.subprocess.CalledProcessError(1, args[0], stderr="signer digest mismatch")
        return completed
    monkeypatch.setattr(verifier.subprocess, "run", run)
    monkeypatch.setattr("sys.argv", ["verify_release_bench.py", "--run-id", str(run_id),
                                    "--attempt", str(attempt), "--candidate-sha", candidate_sha,
                                    "--approved", str(approved_path)])

    if fault is None:
        assert verifier.main() is None
        command = calls[0][0][0]
        assert command[command.index("--signer-digest") + 1] == approved["build_signer_digest"]
        assert (command[command.index("--signer-workflow") + 1]
                == "sixtyops/manager/.github/workflows/build-provenance.yml")
        # The bench calls the build workflow by commit, so its certificate never names a branch.
        assert not any(str(part).startswith("--cert-identity") for part in command)
        assert command[command.index("--repo") + 1] == "sixtyops/manager"
        assert "--deny-self-hosted-runners" in command
    elif fault == "signer":
        with pytest.raises(verifier.subprocess.CalledProcessError):
            verifier.main()
    else:
        with pytest.raises(ValueError, match=message):
            verifier.main()


def test_empty_build_signer_digest_fails_before_github_call(tmp_path, monkeypatch):
    approved = {
        "suite_fingerprint": "suite", "lab_manifest_fingerprint": "lab",
        "dev_bench_workflow_revision": "c" * 40, "build_signer_digest": "",
        "runner_label": "lab-runner",
    }
    path = tmp_path / "approved.json"
    path.write_text(json.dumps(approved))
    monkeypatch.setattr("sys.argv", ["verify_release_bench.py", "--run-id", "1",
                                    "--attempt", "1", "--candidate-sha", "a" * 40,
                                    "--approved", str(path)])
    monkeypatch.setattr(verifier, "api", lambda _path: pytest.fail("API called"))
    with pytest.raises(ValueError, match="build_signer_digest is empty"):
        verifier.main()
