# Release SOP

The operator or explicitly authorized release owner runs this procedure from protected `main`.

1. Collect the release fragments with `scripts/collect_changelog.py`. Review the changelog and version on `main`.
2. Sign the release tag against the reviewed commit. Verify it against the public key in `release/keys/` before publication.
3. Run Build provenance for the signed tag. Record the commit and candidate image digest.
4. Run Dev bench for that digest. Record the successful run ID and attempt. The evidence must bind the exact commit and digest.
5. Dispatch Release with the signed tag, bench run ID, attempt, and stable confirmation. Verify the resulting GitHub release and promoted image digest.

Keep a failed signed tag in place. Diagnose the failing gate before preparing another release.
