# Release, changelog, and script agent rules

Follow [AGENTS.md](../AGENTS.md) first. Apply these rules to `scripts/**`, `release/**`, `changelog.d/**`, and `CHANGELOG.md`.

## Authority boundary

- Release authority stays in [Must not do](../AGENTS.md#must-not-do). Workers must not bump the release version, create, move, or push a release tag, or run the Release workflow.
- Follow [release-sop.md](../docs/release-sop.md) only as the operator or an explicitly approved owner.
- Keep `main` stable because `scripts/install.sh` always pulls `main`. Before 2.0.0, keep Rust changes out of `scripts/install.sh`.

## Changelog fragments

- Add one `changelog.d/<issue-number>.<kind>.md` file for each user-facing change (`added`, `changed`, `fixed`, `removed`, or `security`).
- Write one or two STE lines in the fragment. Do not edit `CHANGELOG.md` in a pull request.
- Keep `changelog.d/` free of `AGENTS.md` files. `scripts/collect_changelog.py` treats every `changelog.d/*.md` file except `README.md` as a fragment. See [changelog.d/README.md](../changelog.d/README.md).
- Run `python scripts/collect_changelog.py --check` to validate fragment names.
- At release time, run `python scripts/collect_changelog.py <version> <date>` to group fragments by kind into `CHANGELOG.md` and remove the fragment files.

## Release and local dev commands

- The Release workflow runs `pytest -v --timeout=60`. CI has no lint job.
- Keep live test commands in [dev-hardware-validation.md](../docs/dev-hardware-validation.md) for the operator or an approved owner. Follow [tests/AGENTS.md](../tests/AGENTS.md) for test boundaries.
- Run `./dev.sh` for local UI and API development without hardware. It creates the schema, runs `scripts/seed_dev_data.py`, and starts the real poller.
- Expect connection errors and backoff because seeded devices use RFC 5737 documentation addresses. The seed script does not mark setup complete.
