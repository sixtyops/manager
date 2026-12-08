"""Mocked checks for the Manager login pre-check."""

import importlib.util
from pathlib import Path

import pytest

MODULE_PATH = Path(__file__).parents[1] / "scripts/bench/manager_login.py"
SPEC = importlib.util.spec_from_file_location("manager_login", MODULE_PATH)
manager_login = importlib.util.module_from_spec(SPEC)
SPEC.loader.exec_module(manager_login)


@pytest.mark.parametrize(("status", "expected"), [(303, 0), (401, 1), (403, 1)])
def test_login_status(monkeypatch, status, expected):
    class Response:
        def __init__(self, status):
            self.status = status

    class Connection:
        def __init__(self, *args, **kwargs):
            pass

        def request(self, *args, **kwargs):
            pass

        def getresponse(self):
            return Response(status)

        def close(self):
            pass

    monkeypatch.setattr(manager_login.http.client, "HTTPSConnection", Connection)
    monkeypatch.setenv("SIXTYOPS_TEST_URL", "https://manager.example")
    monkeypatch.setenv("SIXTYOPS_TEST_CA_FILE", "")
    monkeypatch.setenv("SIXTYOPS_TEST_USER", "devtest")
    monkeypatch.setenv("SIXTYOPS_TEST_PASS", "private-value")

    assert manager_login.main() == expected
