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
