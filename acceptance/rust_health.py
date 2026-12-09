import os

import pytest


REQUIRED_TESTS = (
    "acceptance/test_health.py::test_healthy",
    "acceptance/test_health.py::test_health_turns_degraded_when_database_is_unavailable",
)


class HealthResults:
    def __init__(self):
        self.reports = {nodeid: {} for nodeid in REQUIRED_TESTS}

    def pytest_runtest_logreport(self, report):
        if report.nodeid in self.reports:
            phases = self.reports[report.nodeid]
            phases[report.when] = report.passed and not hasattr(report, "wasxfail")

    def missing_passes(self):
        return [
            nodeid for nodeid, phases in self.reports.items()
            if phases != {"setup": True, "call": True, "teardown": True}
        ]


def main():
    if os.environ.get("ACCEPTANCE_TARGET") != "rust":
        raise SystemExit("Set ACCEPTANCE_TARGET=rust for the Rust health gate.")

    results = HealthResults()
    exit_code = pytest.main(["-v", *REQUIRED_TESTS], plugins=[results])
    missing = results.missing_passes()
    for nodeid in missing:
        print(f"Required Rust health test did not pass: {nodeid}")
    return exit_code or (pytest.ExitCode.TESTS_FAILED if missing else pytest.ExitCode.OK)


if __name__ == "__main__":
    raise SystemExit(main())
