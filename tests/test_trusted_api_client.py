import importlib.util
import io
import json
from pathlib import Path

import pytest

CLIENT_PATH = Path(__file__).parents[1] / "scripts/bench/trusted_api/client.py"
spec = importlib.util.spec_from_file_location("trusted_api_client", CLIENT_PATH)
client = importlib.util.module_from_spec(spec)
spec.loader.exec_module(client)


class Response:
    status = 200

    def __init__(self, data):
        self.data = data

    def read(self, size=-1):
        if not self.data:
            return b""
        result, self.data = self.data[:size], self.data[size:]
        return result

    def __enter__(self):
        return self

    def __exit__(self, *_):
        return False


def test_manifest_requires_every_fixed_case(tmp_path, monkeypatch):
    manifest = tmp_path / "manifest.json"
    manifest.write_text(json.dumps({"version": 1, "required_cases": ["health"]}))
    with pytest.raises(client.ClientError):
        client.run("https://localhost", manifest=manifest, scratch=tmp_path / "scratch")


@pytest.mark.parametrize("health", [None, {}, {"status": None}])
def test_health_requires_explicit_status(monkeypatch, tmp_path, health):
    monkeypatch.setattr(client, "_get", lambda *_: health)
    with pytest.raises(client.ClientError, match="health case failed"):
        client.run("https://localhost", scratch=tmp_path / "scratch")


def test_skip_is_not_an_accepted_result(monkeypatch, tmp_path):
    answers = iter([{"status": "ok"}, {"skipped": True}])
    monkeypatch.setattr(client, "_get", lambda *_: next(answers))
    with pytest.raises(client.ClientError, match="topology case failed"):
        client.run("https://localhost", scratch=tmp_path / "scratch")


def test_oversized_response_fails():
    with pytest.raises(client.ClientError, match="size limit"):
        client._read_limited(Response(b"x" * (client.MAX_BODY + 1)))


def test_forged_verdict_is_not_used(monkeypatch, tmp_path):
    answers = iter([{"status": "ok"}, {"sites": [], "verdict": "FAIL"}])
    monkeypatch.setattr(client, "_get", lambda *_: next(answers))
    result = client.run("https://localhost", scratch=tmp_path / "scratch")
    assert result["verdict"] == "PASS"
    assert "candidate_verdict" not in result


def test_client_source_imports_no_candidate_module():
    source = CLIENT_PATH.read_text()
    assert "import updater" not in source
    assert "tests.conftest" not in source


def test_verified_health_uses_explicit_ca_and_hostname_check(monkeypatch, tmp_path):
    import ssl

    ca = tmp_path / "bench-ca.pem"
    context = ssl.SSLContext(ssl.PROTOCOL_TLS_CLIENT)

    def load_context(*, cafile):
        assert cafile == ca
        return context

    class Connection:
        def request(self, method, path):
            assert (method, path) == ("GET", "/healthz")

        def getresponse(self):
            raise ssl.SSLCertVerificationError("hostname mismatch")

        def close(self):
            pass

    def reject_hostname(host, port, *, context, timeout):
        assert (host, port) == ("127.0.0.1", 8123)
        assert context.verify_mode == ssl.CERT_REQUIRED
        assert context.check_hostname
        return Connection()

    monkeypatch.setattr(client.ssl, "create_default_context", load_context)
    monkeypatch.setattr(client.http.client, "HTTPSConnection", reject_hostname)
    with pytest.raises(client.ClientError, match="API request failed"):
        client.check_health("https://127.0.0.1:8123", cafile=ca)


@pytest.fixture
def plan():
    import hashlib

    return {
        "bootstrap": "fake-bootstrap-password",
        "operator": "fake-operator-password",
        "defaults": {"enabled": True, "username": "fake-lab-user", "password": "fake-lab-password"},
        "artifacts": [("target.bin", hashlib.sha256(b"firmware").hexdigest(), 9)],
    }


class ProvisionAPI:
    base = "https://127.0.0.1:8123"
    location = "/setup"
    send_cookie = True
    operator_role = "operator"
    aps = []
    files = [{"name": "target.bin", "size": 8}]

    def __init__(self):
        self.calls = []
        self.logins = 0

    def request(self, base, method, path, *, cafile, headers, body, status):
        from email.message import Message

        assert base == self.base
        assert cafile == Path("test-ca.pem")
        self.calls.append((method, path))
        if method != "GET":
            assert headers["Origin"] == base
        if path == "/login":
            assert status == 303
            assert "Cookie" not in headers
            self.logins += 1
            response = Message()
            response["Location"] = self.location
            if self.send_cookie:
                response["Set-Cookie"] = f"session_id=fake-session-token-{self.logins}; HttpOnly"
            return response
        cookie = headers["Cookie"]
        is_admin = cookie == "session_id=fake-session-token-1"
        if path == "/logout":
            assert is_admin and status == 303
            response = Message()
            response["Location"] = "/login"
            return response
        answer = {
            "/api/users/me": {"username": "bench" if is_admin else "bench-operator",
                              "role": "admin" if is_admin else self.operator_role},
            "/api/aps": {"aps": self.aps},
            "/api/cpes": {"cpes": []},
            "/api/switches": {"switches": []},
            "/api/users": {},
            "/api/upload-firmware": {"filename": "target.bin", "size": 8},
            "/api/firmware-files": {"files": self.files},
            "/api/auth/device-defaults": {"success": True},
        }[path]
        if path in ("/api/upload-firmware", "/api/firmware-files"):
            assert not is_admin
        if path == "/api/upload-firmware":
            assert body[1] == b"firmware"
            assert int(headers["Content-Length"]) == sum(map(len, body))
        if path in ("/api/users", "/api/auth/device-defaults"):
            assert is_admin
        return json.dumps(answer).encode()

    def provision(self, plan, *, read=lambda *_: b"firmware"):
        admin, operator = [client.Session(self.base, Path("test-ca.pem"), request=self.request)
                           for _ in range(2)]
        client.provision(admin, operator, plan, read=read)
        return admin, operator


@pytest.mark.parametrize("location", ["/setup", ProvisionAPI.base + "/setup"])
def test_provisions_over_same_origin_with_fresh_session(plan, location):
    api = ProvisionAPI()
    api.location = location
    admin, operator = api.provision(plan)
    assert api.calls[-2:] == [("PUT", "/api/auth/device-defaults"), ("POST", "/logout")]
    assert admin.cookie is None
    assert operator.cookie == "session_id=fake-session-token-2"
    assert api.logins == 2


@pytest.mark.parametrize(("attribute", "value", "error"), [
    ("location", "//example.invalid/setup", "redirect"),
    ("location", "http://127.0.0.1:8123/setup", "redirect"),
    ("send_cookie", False, "session cookie"),
    ("operator_role", "admin", "role differs"),
    ("aps", [{"ip": "192.0.2.99"}], "inventory is not empty"),
    ("files", [{"name": "unexpected.bin", "size": 8}], "firmware inventory differs"),
])
def test_bad_provisioning_stops_before_lab_settings(plan, attribute, value, error):
    api = ProvisionAPI()
    setattr(api, attribute, value)
    with pytest.raises(client.ClientError, match=error):
        api.provision(plan)
    assert ("PUT", "/api/auth/device-defaults") not in api.calls
    if attribute != "files":
        assert ("POST", "/api/upload-firmware") not in api.calls


def test_bad_artifact_digest_stops_before_upload(plan):
    api = ProvisionAPI()
    with pytest.raises(client.ClientError, match="digest or size"):
        api.provision(plan, read=lambda *_: b"different firmware")
    assert ("POST", "/api/upload-firmware") not in api.calls
    assert ("PUT", "/api/auth/device-defaults") not in api.calls


@pytest.mark.parametrize("fails", [False, True])
def test_provision_cli_output_contains_no_credentials(plan, monkeypatch, capsys, fails):
    monkeypatch.setattr(client.sys, "argv", ["client", "--provision", ProvisionAPI.base, "test-ca.pem"])
    monkeypatch.setattr(client.sys, "stdin", type("Input", (), {"buffer": io.BytesIO(json.dumps(plan).encode())})())
    monkeypatch.setattr(client, "check_health", lambda *_, **__: None)
    api = ProvisionAPI()
    original_provision = client.provision
    session = client.Session
    monkeypatch.setattr(client, "Session", lambda *args: session(*args, request=api.request))

    def provision(*args):
        original_provision(*args, read=lambda *_: b"firmware")
        if fails:
            raise ValueError(plan["bootstrap"])

    monkeypatch.setattr(client, "provision", provision)
    assert client.main() == int(fails)
    stdout, stderr = capsys.readouterr()
    assert stdout == ""
    assert stderr == ("candidate account or input provisioning failed\n" if fails else "")


def test_lab_firmware_submits_one_device_in_one_bank():
    from urllib.parse import parse_qs

    def request(base, method, path, **kwargs):
        assert method == "POST" and path == "/api/update-device"
        assert kwargs["headers"]["Origin"] == base
        assert parse_qs(kwargs["body"]) == {
            "ip": ["192.0.2.11"], "firmware_file": ["target.bin"],
            "firmware_file_303l": ["target.bin"], "bank_mode": ["one"],
        }
        return b'{"job_id":"abc12345","device_count":1}'

    session = client.Session("https://127.0.0.1:8443", None, request=request)
    command = {"action": "start", "ip": "192.0.2.11", "image": "target.bin"}
    assert client.firmware_command(session, command) == "abc12345"


@pytest.mark.parametrize("change", [{"bank_mode": "both"}, {"devices": {}}, {"job_id": "12345678"}])
def test_lab_firmware_refuses_mismatched_job(change):
    result = {"job_id": "abc12345", "bank_mode": "one", "status": "completed",
              "completed_at": "2026-12-05T00:00:00", "cancelled": False,
              "devices": {"192.0.2.11": {"role": "cpe", "status": "success"}}}
    session = client.Session("https://127.0.0.1:8443", None,
                             request=lambda *a, **kw: json.dumps({**result, **change}).encode())
    with pytest.raises(client.ClientError, match="identity differs"):
        client.firmware_command(session, {"action": "status", "job": "abc12345",
                                          "ip": "192.0.2.11", "role": "cpe"})


@pytest.mark.parametrize("extra_cpe", [False, True])
def test_lab_enrollment_checks_exact_inventory(extra_cpe):
    ap, cpe = "192.0.2.10", "192.0.2.11"

    class Session:
        def send(self, method, path, **kwargs):
            assert (method, path) == ("POST", "/api/aps")
            assert kwargs["body"] == f"ip={ap}&username=lab-user&password=lab-password"
            return json.dumps({"ip": ap}).encode()

        def json(self, method, path):
            assert method == "GET"
            cpes = [{"ip": cpe, "ap_ip": ap}]
            if extra_cpe:
                cpes.append({"ip": "192.0.2.12", "ap_ip": ap})
            return {"/api/cpes": {"cpes": cpes}, "/api/switches": {"switches": []},
                    "/api/aps": {"aps": [{"ip": ap}]}}[path]

    plan = {"ap": ap, "cpe": cpe, "username": "lab-user", "password": "lab-password"}
    if extra_cpe:
        with pytest.raises(client.ClientError, match="inventory differs"):
            client.verify_lab_inventory(Session(), plan)
    else:
        client.verify_lab_inventory(Session(), plan)
