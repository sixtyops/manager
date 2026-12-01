# Release SOP

**Key points:** This procedure is for the operator or an owner with explicit
release approval. Loop workers must not bump the version, create, move, or
push a release tag, or run the Release workflow. A merge grant does not grant
release authority. Follow [Agent rules](../AGENTS.md#agent-rules).

**Detail:** The steps below describe the approved release process.

## Release validation

The Release workflow checks the signed tag after it exists and before
publication. It requires the `SIXTYOPS_TEST_URL`, `SIXTYOPS_TEST_USER`, and
`SIXTYOPS_TEST_PASS` repository secrets. It logs in to the development
Manager and requires `/api/system/info` to report the tag version. If that
endpoint reports a commit, the workflow also requires the tagged commit.
The current endpoint reports no commit, so validation checks the version.

The workflow then runs the read-only integration lane used by the bench
wrapper. Set `SIXTYOPS_TEST_AP_IP` and `SIXTYOPS_TEST_SWITCH_IP` as optional
repository secrets. Tests that need an unconfigured device skip. The workflow
masks credentials and device addresses in its logs. A failed version check or
integration test stops publication. Do not run write, settings, scheduler,
firmware, config push, or RADIUS rollout checks during release.

Every release is a **GPG-signed tag on `main`**: merge the
version-bump PR first, then sign the tag at `origin/main` and push the tag by
name. Dev tags start validation and publish only after it passes; stable tags
need the manual workflow approval. Unsigned tags are refused by CI and by
every fielded instance.

The tag *is* the code customers run: self-update checks it out and rebuilds on
hosts that hold the Docker socket. The signature is what makes that safe, so
the order and the signing flags below are load-bearing, not style. Dev-channel
installs pick up pre-releases automatically; stable-channel installs only see
full releases. How the machinery works: [release-system.md](release-system.md);
trust model: [self-update-signing.md](self-update-signing.md).

## One-time setup (per release machine)

- Import the release signing key (fingerprint
  `E2C19E86B24A87283068AEFAF2D6F70883960DCE`) into your gpg keyring.
- Give gpg a passphrase prompt that works where you cut releases:
  - **Interactive terminal:** add `export GPG_TTY=$(tty)` to your shell rc —
    without it the prompt fails with "Inappropriate ioctl for device".
  - **macOS, including non-interactive shells** (agent sessions and scripts
    have no tty, so terminal pinentry can't prompt and signing just fails):
    ```bash
    brew install pinentry-mac
    echo "pinentry-program $(brew --prefix)/bin/pinentry-mac" >> ~/.gnupg/gpg-agent.conf
    gpgconf --kill gpg-agent
    ```
    The passphrase dialog pops on the desktop — someone must be at the
    machine to enter it.

## Dev release (`vX.Y.Z-devN`)

Keep each dev release body short: include Highlights, Known risks, a link to
the full change list, and the image line. Keep it under the in-app 2,000-character limit.

### One-command path

The operator runs this command on the machine that holds the release key:

```bash
scripts/release-dev.sh <full-commit-sha>
```

The script fetches `origin`, checks that the commit is the current `main` head,
checks CI and the dev version, and refuses an existing tag. It shows the
version, commit, and changes since the last tag. The operator confirms with one
`yes`; use `--yes` only when the operator has already authorized the release.
The script signs and verifies the tag, pushes only that tag, watches its
Release run, and prints the GitHub Release and GHCR tags. Only the operator signs
and pushes release tags. The script does not move branches or use `--tags`.
It warns if the website install snippet does not pin the new image tag.

### Manual fallback

1. Collect the pull request fragments into the changelog before the version
   bump: `python scripts/collect_changelog.py X.Y.Z-devN YYYY-MM-DD`. Review
   the new version section and confirm the fragment files were removed.
2. **Bump on a branch, merge the PR first.** Update `updater/__init__.py`,
   `pyproject.toml`, and the pinned image tag in `website/index.html`. Tagging
   before the bump is on `main` creates a tag whose code claims the wrong
   version — clients refuse it.
3. **The operator signs the tag at `origin/main` and verifies before pushing:**
   ```bash
   git fetch origin
   git -c gpg.format=openpgp -c user.signingkey=E2C19E86B24A87283068AEFAF2D6F70883960DCE \
     tag -s vX.Y.Z-devN -m "vX.Y.Z-devN" origin/main
   git verify-tag vX.Y.Z-devN   # expect: Good signature ... SixtyOps Manager Release Signing
   git push origin vX.Y.Z-devN  # push the tag by name — never `--tags`
   ```
   The `-c` overrides force the GPG release key; without them git uses the
   machine's default (e.g. SSH/1Password) and produces a tag the gate rejects.
4. The tag push auto-runs **Release**: tests, development-instance version
   check, and read-only integration lane → signature gate → GitHub pre-release →
   `ghcr.io/sixtyops/manager:vX.Y.Z-devN` + `:dev`. The signed tag must exist
   to start validation. The workflow creates no GitHub Release or GHCR image,
   and does not move `:dev`, until validation passes. Watch it under Actions
   (`gh run watch`).

## Stable release (`vX.Y.Z`)

1. Collect the pull request fragments into the changelog:
   `python scripts/collect_changelog.py X.Y.Z YYYY-MM-DD`. Review the new
   version section and confirm the fragment files were removed. Bump to the
   stable version on a branch and merge the PR.
2. Sign + verify + push the tag exactly as above.
3. **Actions → Release → Run workflow**, enter the tag, type `RELEASE`.
4. Publishes the GitHub Release and `:vX.Y.Z` + `:latest`; the non-prerelease
   publish also triggers the appliance build.

## Verify

- `gh release view vX.Y.Z-devN` — release exists, correct prerelease flag.
- Image tags: `gh api "/orgs/sixtyops/packages/container/manager/versions?per_page=3" --jq '.[].metadata.container.tags'`
- In-app: Settings → Updates on the dev host offers/applies the new version.

## If release validation fails

A failed validation leaves the operator-signed tag in the repository without a
GitHub Release or GHCR image. The signed tag is the trust root; the workflow
cannot validate before the tag exists. Fix forward:

1. Read the failed validation output and address the cause.
2. Land any code or workflow fix on `main` via PR, then bump to the next `devN`.
3. Sign and push the next tag per the steps above. Do not delete or move the
   failed signed tag. A tag push runs the workflow from that tagged commit, so
   workflow fixes apply only to tags created after they merge.

If a later release stage fails after validation passes, check Actions and the
GitHub Release and GHCR state before retrying. Fix forward with the next
version; do not assume that all publication steps completed together.

## Hosted build provenance dry run

Dispatch **Build provenance** from protected `main` with an existing signed
development tag. Record the pushed candidate image digest from the successful
run. In a trusted local clone, verify the tag with the release key and resolve
the same tag object to its commit.

Set `TAG` to the verified tag name, `SHA` to its full commit SHA, and
`DIGEST` to the candidate image digest (including `sha256:`). Verify the
signed source predicate for that exact digest.

```bash
set -o pipefail
gh attestation verify "oci://ghcr.io/sixtyops/manager@${DIGEST}" \
  --repo sixtyops/manager \
  --cert-identity https://github.com/sixtyops/manager/.github/workflows/build-provenance.yml@refs/heads/main \
  --deny-self-hosted-runners \
  --predicate-type https://github.com/sixtyops/manager/attestations/verified-source/v1 \
  --format json |
  jq -e --arg tag "$TAG" --arg sha "$SHA" \
    'any(.[].verificationResult.statement.predicate; .tag == $tag and .sha == $sha)'
```

The check passes when the signed predicate matches both the tag and the commit.
Use the verified-source predicate for this check because the default SLSA
predicate identifies the workflow run's source.

## Version conventions

- **App version (Dev)**: `X.Y.Z-devN` in code, `vX.Y.Z-devN` in tags
- **App version (Stable)**: `X.Y.Z` in code, `vX.Y.Z` in tags
- `updater/__init__.py` is the source of truth for app version
- Default release-check repo is `sixtyops/manager` (`GITHUB_REPO` can override)
- Self-update checks out git tags from the mounted source repo (`/app/repo`),
  so release tags must exist in the code repo.

## Release notes

- **Dev releases**: auto-generated from commit messages between tags.
  Each release also links to the GHCR Docker image.
- **Stable releases**: auto-generated by GitHub from PR titles, categorized
  by label (`feature`, `bug`, `chore`, `docs`, `ci`) via `.github/release.yml`.
- **PR labels are auto-applied** by `.github/workflows/auto-label.yml` from
  conventional commit prefixes in the PR title (`feat:` → `feature`,
  `fix:` → `bug`, `chore:` → `chore`, etc.). No manual labeling needed.
- **Write clear PR titles**: they become the stable release note line items.
  Use conventional format: `feat: add X`, `fix: resolve Y`, `chore: update Z`.
- **CHANGELOG.md**: Add one or two STE lines to
  `changelog.d/<issue-number>.<kind>.md` for each notable change. Do not edit
  `CHANGELOG.md` in a pull request. At release time, run
  `python scripts/collect_changelog.py <version> <date>` to group fragments
  under the version header and remove the fragment files.
- Release notes are displayed inline in the app's Settings > Updates panel.
  The backend fetches up to 2000 characters of the GitHub release body.
