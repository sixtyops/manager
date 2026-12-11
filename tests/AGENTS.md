# Test and acceptance agent rules

Follow [AGENTS.md](../AGENTS.md) first. Apply these rules to `tests/**` and `acceptance/**`.

## Offline and CI test commands

- Use Python 3.12 or newer. Exclude `tests/integration` for every ordinary offline worker run:

```bash
export PYTEST_ADDOPTS="--ignore=tests/integration"
pytest -v
```

- CI runs `pytest -v` from `.github/workflows/ci.yml`. The Release workflow runs `pytest -v --timeout=60`. CI has no lint job.
- Follow [acceptance/README.md](../acceptance/README.md) for black-box acceptance tests in `acceptance/`.

## Integration test boundary

- Keep `tests/integration` out of ordinary worker runs (see [Must not do](../AGENTS.md#must-not-do)).
- For an owner-assigned dev host run under [dev-hardware-validation.md](../docs/dev-hardware-validation.md#dev-host-run-procedure), run only the named integration tests. Target only the authorized dev host and dedicated lab devices.
- Keep live test commands in [dev-hardware-validation.md](../docs/dev-hardware-validation.md) for the operator or an approved owner.

## Safety and rollout invariants

- Never weaken [test_rollout_invariants.py](test_rollout_invariants.py). Test cutoff, restart, Firmware Hold, recovery, and stop-on-first-failure there.
- Reviewers and owners use [safety and bench checks](https://github.com/isolson/agentic-processes/blob/master/docs/safety-and-bench-checks.md) for bench, safety-gate, deploy, and test work.
