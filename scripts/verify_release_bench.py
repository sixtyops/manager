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
    for key in ("suite_fingerprint", "lab_manifest_fingerprint", "dev_bench_workflow_revision", "runner_label"):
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
    if (artifact.get("workflow_run", {}).get("id") != run["id"] or artifact.get("name") != f"bench-acceptance-{run['id']}-{attempt}"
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
    return True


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
    workflow = api(f"actions/runs/{args.run_id}/attempts/{args.attempt}")
    jobs = api(f"actions/runs/{args.run_id}/attempts/{args.attempt}/jobs?per_page=100")["jobs"]
    if not jobs or any(job.get("conclusion") != "success" for job in jobs):
        raise ValueError("selected attempt has failed jobs")
    if not any(approved["runner_label"] in (job.get("labels") or []) for job in jobs):
        raise ValueError("permitted runner label missing")
    workflow.update({"event": workflow.get("event"), "path": workflow.get("path"), "head_sha": workflow.get("head_sha"),
                     "runner_label": approved["runner_label"], "id": args.run_id,
                     "conclusion": workflow.get("conclusion")})
    artifacts = api(f"actions/runs/{args.run_id}/artifacts")["artifacts"]
    matching = [item for item in artifacts if item["name"] == f"bench-acceptance-{args.run_id}-{args.attempt}"]
    if len(matching) != 1:
        raise ValueError("artifact is missing or ambiguous")
    artifact = matching[0]
    with urllib.request.urlopen(artifact["archive_download_url"], timeout=30) as response:
        archive = response.read(LIMIT * 2 + 1)
    artifact["archive"] = archive
    raw = read_acceptance_zip(archive)
    record = acceptance_contract.validate(raw)
    verify(record, approved, workflow, args.attempt, args.candidate_sha,
           {**artifact, "workflow_run": {"id": args.run_id}, "digest": artifact.get("digest")}, __import__("time").time())
    subprocess.run(["gh", "attestation", "verify", "oci://ghcr.io/sixtyops/manager@" + record["digest"], "-R", "sixtyops/manager",
                    "--source-repo", "sixtyops/manager", "--source-digest", args.candidate_sha], check=True)


if __name__ == "__main__":
    try:
        main()
    except Exception as error:
        raise SystemExit(f"Release bench verification failed: {error}") from None
