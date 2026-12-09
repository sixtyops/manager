"""Mocked checks for the Manager login pre-check."""

import importlib.util
import ssl
from pathlib import Path

import pytest

MODULE_PATH = Path(__file__).parents[1] / "scripts/bench/manager_login.py"
SPEC = importlib.util.spec_from_file_location("manager_login", MODULE_PATH)
manager_login = importlib.util.module_from_spec(SPEC)
SPEC.loader.exec_module(manager_login)


@pytest.mark.parametrize(
    ("status", "location", "cookies", "expected"),
    [
        (303, "/", ["session_id=synthetic-session-cookie; Path=/"], 0),
        (303, "/setup", ["session_id=synthetic-session-cookie; Path=/"], 0),
        (303, "/", [], 1),
        (303, "https://other.example/", ["session_id=synthetic-session-cookie; Path=/"], 1),
        (303, "/login", ["session_id=synthetic-session-cookie; Path=/"], 1),
        (401, None, [], 1),
        (403, None, [], 1),
    ],
)
def test_login_requires_local_redirect_and_session_cookie(
    monkeypatch, status, location, cookies, expected
):
    context = object()
    monkeypatch.setattr(manager_login, "_manager_ssl_context", lambda path, checkout: context)

    class Headers:
        def get_all(self, name, default=None):
            values = {"Location": [location] if location else [], "Set-Cookie": cookies}
            return values.get(name, default or [])

    class Response:
        def __enter__(self):
            return self

        def __exit__(self, *args):
            pass

        def __init__(self, status):
            self.status = status
            self.headers = Headers()

    class Connection:
        def __init__(self, *args, **kwargs):
            assert kwargs["context"] is context

        def request(self, *args, **kwargs):
            pass

        def getresponse(self):
            return Response(status)

        def close(self):
            pass

    monkeypatch.setattr(manager_login.http.client, "HTTPSConnection", Connection)
    monkeypatch.setenv("SIXTYOPS_TEST_URL", "https://manager.example")
    monkeypatch.setenv("SIXTYOPS_TEST_CA_FILE", "/tmp/verified-ca.pem")
    monkeypatch.setenv("SIXTYOPS_TEST_USER", "devtest")
    monkeypatch.setenv("SIXTYOPS_TEST_PASS", "private-value")

    assert manager_login.main() == expected


def test_login_rejects_unsafe_certificate_before_sending_password(monkeypatch, tmp_path):
    ca_file = tmp_path / "manager-ca.pem"
    ca_file.write_text("certificate")
    ca_file.chmod(0o666)
    monkeypatch.setenv("SIXTYOPS_TEST_URL", "https://manager.example")
    monkeypatch.setenv("SIXTYOPS_TEST_CA_FILE", str(ca_file))
    monkeypatch.setenv("SIXTYOPS_TEST_USER", "devtest")
    monkeypatch.setenv("SIXTYOPS_TEST_PASS", "private-value")

    def forbidden_request(*args, **kwargs):
        pytest.fail("the login request ran before the CA permissions check")

    monkeypatch.setattr(manager_login.http.client, "HTTPSConnection", forbidden_request)

    assert manager_login.main() == 1


def test_integration_login_without_ca_uses_verified_system_trust(monkeypatch):
    class Headers:
        def get_all(self, name, default=None):
            return {"Location": ["/"], "Set-Cookie": ["session_id=synthetic-session-cookie; Path=/"]}.get(name, default or [])

    class Response:
        def __enter__(self):
            return self

        def __exit__(self, *args):
            pass

        status = 303
        headers = Headers()

    class Connection:
        def __init__(self, host, port, *, context, timeout):
            assert context.verify_mode == ssl.CERT_REQUIRED
            assert context.check_hostname is True

        def request(self, *args, **kwargs):
            pass

        def getresponse(self):
            return Response()

        def close(self):
            pass

    monkeypatch.setattr(manager_login, "_manager_ssl_context", lambda *args: pytest.fail("unexpected CA load"))
    monkeypatch.setattr(manager_login.http.client, "HTTPSConnection", Connection)
    monkeypatch.setenv("SIXTYOPS_TEST_URL", "https://manager.example")
    monkeypatch.setenv("SIXTYOPS_TEST_CA_FILE", "")
    monkeypatch.setenv("SIXTYOPS_TEST_USER", "devtest")
    monkeypatch.setenv("SIXTYOPS_TEST_PASS", "private-value")

    assert manager_login.main("integration") == 0


def test_lab_update_login_precheck_accepts_the_mode_with_the_manager_ca(monkeypatch):
    class Headers:
        def get_all(self, name, default=None):
            return {"Location": ["/"], "Set-Cookie": ["session_id=synthetic-session-cookie; Path=/"]}.get(name, default or [])

    class Response:
        status = 303
        headers = Headers()

        def __enter__(self):
            return self

        def __exit__(self, *args):
            pass

    class Connection:
        def __init__(self, *args, **kwargs):
            pass

        def request(self, *args, **kwargs):
            pass

        def getresponse(self):
            return Response()

        def close(self):
            pass

    monkeypatch.setattr(manager_login, "_manager_ssl_context", lambda *args: object())
    monkeypatch.setattr(manager_login.http.client, "HTTPSConnection", Connection)
    monkeypatch.setenv("SIXTYOPS_TEST_URL", "https://manager.example")
    monkeypatch.setenv("SIXTYOPS_TEST_CA_FILE", "/tmp/verified-ca.pem")
    monkeypatch.setenv("SIXTYOPS_TEST_USER", "devtest")
    monkeypatch.setenv("SIXTYOPS_TEST_PASS", "private-value")

    assert manager_login.main("lab-update") == 0


def test_firmware_stop_login_requires_ca_before_sending_password(monkeypatch):
    monkeypatch.setenv("SIXTYOPS_TEST_URL", "https://manager.example")
    monkeypatch.setenv("SIXTYOPS_TEST_CA_FILE", "")
    monkeypatch.setenv("SIXTYOPS_TEST_USER", "devtest")
    monkeypatch.setenv("SIXTYOPS_TEST_PASS", "private-value")
    monkeypatch.setattr(
        manager_login.http.client, "HTTPSConnection",
        lambda *args, **kwargs: pytest.fail("the login request ran without a CA file"),
    )

    assert manager_login.main("firmware-stop") == 1
