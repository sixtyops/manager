import importlib.util
from pathlib import Path

import pytest

MODULE = Path(__file__).resolve().parents[1] / "scripts/bench/rollback_drill.py"
SPEC = importlib.util.spec_from_file_location("rollback_drill", MODULE)
drill_mod = importlib.util.module_from_spec(SPEC)
SPEC.loader.exec_module(drill_mod)

A = {"image": "sha:a", "health": "healthy", "healthz": '{"db":"ok"}', "level": "7",
     "devices": "3", "keys": "k1", "src_level": "7", "free_gb": "20"}


class FakeHolder:
    def __init__(self, refuse=()):
        self.acquired, self.pending, self.sent, self.refuse = True, False, [], set(refuse)
        self.kept = None

    def send(self, command, data):
        self.sent.append((command, (data or {}).get("step")))
        if (command, (data or {}).get("step")) in self.refuse or command in self.refuse:
            raise drill_mod.Fail(f"lock holder refused {command}")

    def run(self, *args):
        return drill_mod.remote("h", *args)

    def close(self, keep=False):
        self.kept = keep


def run(monkeypatch, holder, results):
    calls = []

    def remote(host, name, *args):
        calls.append(name)
        out = results.get(name, {})
        if isinstance(out, Exception):
            raise out
        return dict(out)

    monkeypatch.setattr(drill_mod, "remote", remote)
    monkeypatch.setattr(drill_mod, "Holder", lambda host: holder)
    try:
        return drill_mod.drill("h", False, lambda *a: None), calls
    except BaseException as exc:  # noqa: BLE001 - tests inspect the exit
        return exc, calls


GOOD = {
    "check": A, "build": {"b_image": "sha:b"},
    "backup": {"level": "7", "backup_level": "7", "keys": "k1", "backup_keys": "k1"},
    "upgrade": {"image": "sha:b", "health": "healthy", "level": "8"},
    "restore": A, "start": A, "cleanup": {"cleaned": "1"},
}


def test_pass_checks_holder_before_each_write(monkeypatch):
    h = FakeHolder()
    result, calls = run(monkeypatch, h, GOOD)
    assert result.startswith("PASS")
    assert calls == ["check", "build", "check", "backup", "upgrade", "restore", "cleanup"]
    assert h.sent == [("reserve", None), ("audit", "build"), ("audit", "backup"), ("audit", "upgrade"),
                      ("audit", "restore"), ("audit", "cleanup"), ("verified", "restore")]
    assert h.kept is False


def test_rejected_reserve_does_not_touch_service(monkeypatch):
    h = FakeHolder(refuse={"reserve"})
    result, calls = run(monkeypatch, h, GOOD)
    assert isinstance(result, drill_mod.Fail)
    assert "start" not in calls and "restore" not in calls
    assert h.kept is False


def test_lost_lock_stops_writes_and_keeps_record(monkeypatch):
    h = FakeHolder(refuse={("audit", "upgrade"), ("audit", "restore")})
    result, calls = run(monkeypatch, h, GOOD)
    assert isinstance(result, SystemExit) and result.code == 2
    assert "upgrade" not in calls and "restore" not in calls
    assert h.kept is True


def test_unreadable_keys_stop_before_lock(monkeypatch):
    h = FakeHolder()
    result, calls = run(monkeypatch, h, {**GOOD, "check": {**A, "keys": ""}})
    assert isinstance(result, drill_mod.Fail) and calls == ["check"] and h.sent == []


def test_recovery_uses_full_verifier(monkeypatch):
    bad_keys = {**A, "keys": "other"}
    results = {**GOOD, "upgrade": drill_mod.Fail("step upgrade exit 1"), "restore": bad_keys}
    h = FakeHolder()
    result, calls = run(monkeypatch, h, results)
    assert isinstance(result, SystemExit) and result.code == 2
    assert ("verified", "recover") not in h.sent
    assert h.kept is True


def test_verified_recovery_reraises_for_retry(monkeypatch):
    results = {**GOOD, "upgrade": drill_mod.Fail("step upgrade exit 1")}
    h = FakeHolder()
    result, calls = run(monkeypatch, h, results)
    assert isinstance(result, drill_mod.Fail)
    assert ("verified", "recover") in h.sent and h.kept is False


@pytest.mark.parametrize("url", ["", "http://kuma/x", 'https://k/x" -o /tmp/y'])
def test_push_url_rejects_unsafe(monkeypatch, tmp_path, url):
    monkeypatch.setattr(drill_mod, "TOKENS", tmp_path / "none")
    monkeypatch.setenv(drill_mod.PUSH_VAR, url)
    assert drill_mod.push_url() == ""


def test_push_url_from_tokens_file(monkeypatch, tmp_path):
    tokens = tmp_path / "tokens.env"
    tokens.write_text("OTHER=1\nexport ROLLBACK_DRILL_PUSH_URL='https://kuma.example/api/push/abc'\n")
    monkeypatch.setattr(drill_mod, "TOKENS", tokens)
    monkeypatch.delenv(drill_mod.PUSH_VAR, raising=False)
    assert drill_mod.push_url() == "https://kuma.example/api/push/abc"
