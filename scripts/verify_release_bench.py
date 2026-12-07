#!/usr/bin/env python3
"""Verify a selected dev-bench run and its acceptance artifact."""
import argparse
import hashlib
import json
import os
from pathlib import Path
import re
import subprocess
import sys
import urllib.request
import zipfile

sys.path.insert(0, str(Path(__file__).resolve().parents[1] / "dev-host/bench-controller"))
import acceptance_contract

LIMIT = 8192


def read_acceptance_zip(raw_archive):
    import io

    with zipfile.ZipFile(io.BytesIO(raw_archive)) as archive:
        entries = archive.infolist()
        if len(entries) != 1:
            raise ValueError("unsafe or substituted artifact entries")
        entry = entries[0]
        mode = (entry.external_attr >> 16) & 0o170000
        if (entry.filename != "bench-acceptance.json" or entry.is_dir()
                or mode in (0o040000, 0o120000) or entry.file_size > LIMIT
                or entry.compress_size > LIMIT):
            raise ValueError("unsafe or substituted artifact entries")
        with archive.open(entry) as member:
            raw = member.read(LIMIT + 1)
        if len(raw) > LIMIT:
            raise ValueError("acceptance record exceeds size limit")
        return raw


def unique(pairs):
    result = {}
    for key, value in pairs:
        if key in result:
            raise ValueError("duplicate JSON key")
        result[key] = value
    return result


def verify(record, approved, run, attempt, candidate_sha, artifact, now):
    for key in ("suite_fingerprint", "lab_manifest_fingerprint", "dev_bench_workflow_revision", "build_signer_digest", "runner_label"):
        if not approved.get(key):
            raise ValueError(f"approved-bench.json {key} is empty")
    for key, actual in (("suite_fingerprint", record.get("suite_revision")),
                        ("lab_manifest_fingerprint", record.get("lab_manifest"))):
        if approved[key] != actual:
            raise ValueError(f"{key} mismatch")
    if record["request_id"] != f"{run['id']}-{attempt}":
        raise ValueError("request_id mismatch")
    if record["sha"] != candidate_sha:
        raise ValueError("candidate SHA mismatch")
    if run.get("event") != "workflow_dispatch" or run.get("path") != approved["dev_bench_workflow_path"]:
        raise ValueError("workflow identity mismatch")
    if run.get("head_sha") != approved["dev_bench_workflow_revision"]:
        raise ValueError("workflow revision mismatch")
    if run.get("runner_label") != approved["runner_label"] or run.get("conclusion") != "success":
        raise ValueError("runner or run conclusion mismatch")
    artifact_run = artifact.get("workflow_run") or {}
    if (artifact_run.get("id") != run["id"] or artifact_run.get("head_sha") != run.get("head_sha")
            or artifact.get("name") != f"bench-acceptance-{run['id']}-{attempt}"
            or artifact.get("expired") or artifact.get("digest") != "sha256:" + hashlib.sha256(artifact["archive"]).hexdigest()):
        raise ValueError("artifact binding, expiry, or digest mismatch")
    if len(artifact["archive"]) > LIMIT * 2:
        raise ValueError("artifact archive exceeds size limit")
    raw = read_acceptance_zip(artifact["archive"])
    validated = acceptance_contract.validate(raw)
    if validated != record:
        raise ValueError("artifact record substitution")
    if not re.fullmatch(r"[0-9a-f]{40}", candidate_sha):
        raise ValueError("invalid candidate SHA")
    if now - record["completed_at"] >= 40 * 60 or now < record["completed_at"]:
        raise ValueError("acceptance evidence is stale or future-dated")
    if record["run_id"] == "":
        raise ValueError("controller run ID is empty")
    return record["digest"]


def api(path):
    req = urllib.request.Request("https://api.github.com/repos/sixtyops/manager/" + path,
                                 headers={"Authorization": "Bearer " + os.environ["GH_TOKEN"], "Accept": "application/vnd.github+json"})
    with urllib.request.urlopen(req, timeout=30) as response:
        return json.load(response)


def main():
    parser = argparse.ArgumentParser()
    parser.add_argument("--run-id", required=True, type=int)
    parser.add_argument("--attempt", required=True, type=int)
    parser.add_argument("--candidate-sha", required=True)
    parser.add_argument("--approved", type=Path, default=Path("release/approved-bench.json"))
    args = parser.parse_args()
    approved = json.loads(args.approved.read_text())
    for key in ("suite_fingerprint", "lab_manifest_fingerprint", "dev_bench_workflow_revision", "build_signer_digest", "runner_label"):
        if not approved.get(key):
            raise ValueError(f"approved-bench.json {key} is empty")
    workflow = api(f"actions/runs/{args.run_id}/attempts/{args.attempt}")
    if workflow.get("id") != args.run_id or workflow.get("run_attempt") != args.attempt:
        raise ValueError("selected workflow run or attempt mismatch")
    jobs = api(f"actions/runs/{args.run_id}/attempts/{args.attempt}/jobs?per_page=100")["jobs"]
    if not jobs or any(job.get("conclusion") != "success" for job in jobs):
        raise ValueError("selected attempt has failed jobs")
    if not any(approved["runner_label"] in (job.get("labels") or []) for job in jobs):
        raise ValueError("permitted runner label missing")
    workflow["runner_label"] = approved["runner_label"]
    artifacts = api(f"actions/runs/{args.run_id}/artifacts")["artifacts"]
    matching = [item for item in artifacts if item["name"] == f"bench-acceptance-{args.run_id}-{args.attempt}"]
    if len(matching) != 1:
        raise ValueError("artifact is missing or ambiguous")
    artifact = matching[0]
    request = urllib.request.Request(artifact["archive_download_url"], headers={
        "Authorization": "Bearer " + os.environ["GH_TOKEN"],
        "Accept": "application/vnd.github+json",
    })
    with urllib.request.urlopen(request, timeout=30) as response:
        archive = response.read(LIMIT * 2 + 1)
    artifact["archive"] = archive
    raw = read_acceptance_zip(archive)
    record = acceptance_contract.validate(raw)
    digest = verify(record, approved, workflow, workflow["run_attempt"], args.candidate_sha,
                    artifact, __import__("time").time())
    result = subprocess.run([
        "gh", "attestation", "verify", "oci://ghcr.io/sixtyops/manager@" + record["digest"],
        "--repo", "sixtyops/manager",
        "--cert-identity", "https://github.com/sixtyops/manager/.github/workflows/build-provenance.yml@refs/heads/main",
        "--signer-digest", approved["build_signer_digest"],
        "--deny-self-hosted-runners",
        "--predicate-type", "https://github.com/sixtyops/manager/attestations/verified-source/v1",
        "--format", "json",
    ], check=True, capture_output=True, text=True)
    release_tag = os.environ["RELEASE_TAG"]
    attestations = json.loads(result.stdout)
    if not any(
        item.get("verificationResult", {}).get("statement", {}).get("predicate", {}).get("tag") == release_tag
        and item.get("verificationResult", {}).get("statement", {}).get("predicate", {}).get("sha") == args.candidate_sha
        for item in attestations
    ):
        raise ValueError("signed source predicate does not match release tag and commit")
    if os.environ.get("GITHUB_OUTPUT"):
        with open(os.environ["GITHUB_OUTPUT"], "a", encoding="utf-8") as output:
            output.write(f"digest={digest}\n")


if __name__ == "__main__":
    try:
        main()
    except Exception as error:
        raise SystemExit(f"Release bench verification failed: {error}") from None
