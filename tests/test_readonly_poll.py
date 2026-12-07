import hashlib
from types import SimpleNamespace
from unittest.mock import AsyncMock

import pytest

from scripts.bench import readonly_poll


def _fp(value):
    return hashlib.sha256(value.lower().encode()).hexdigest()[:12]


@pytest.mark.asyncio
async def test_poll_prints_interface_and_cpe_fingerprints(monkeypatch, capsys):
    client = SimpleNamespace(
        login=AsyncMock(return_value=True),
        get_device_info=AsyncMock(return_value=SimpleNamespace(
            model="TNA-303", current_version="1.2.3", active_bank=1,
            bank1_version="1.2.3", bank2_version="1.2.2",
            macs={"br0": "aa:bb:cc:dd:ee:ff", "eth0": "11:22:33:44:55:66"},
        )),
        get_connected_cpes=AsyncMock(return_value=[
            SimpleNamespace(ip="192.0.2.4", mac="22:33:44:55:66:77"),
            SimpleNamespace(ip="192.0.2.3", mac="12:23:34:45:56:67"),
        ]),
    )
    monkeypatch.setattr(readonly_poll, "REQUIRED_ENV", (
        "SIXTYOPS_BENCH_AP_IP", "SIXTYOPS_BENCH_AP_USER", "SIXTYOPS_BENCH_AP_PASS",
    ))
    monkeypatch.setenv("SIXTYOPS_BENCH_AP_IP", "192.0.2.1")
    monkeypatch.setenv("SIXTYOPS_BENCH_AP_USER", "bench")
    monkeypatch.setenv("SIXTYOPS_BENCH_AP_PASS", "secret")
    monkeypatch.setattr("updater.vendors.tachyon.client.TachyonClient", lambda *args: client)

    assert await readonly_poll._poll() == 0

    output = capsys.readouterr().out
    assert f"local-poll: ap_mac_br0_fp={_fp('aa:bb:cc:dd:ee:ff')}" in output
    assert f"local-poll: ap_mac_eth0_fp={_fp('11:22:33:44:55:66')}" in output
    assert f"local-poll: cpe_1_ip_fp={_fp('192.0.2.3')} mac_fp={_fp('12:23:34:45:56:67')}" in output
    assert f"local-poll: cpe_2_ip_fp={_fp('192.0.2.4')} mac_fp={_fp('22:33:44:55:66:77')}" in output
    for raw in ("192.0.2.1", "192.0.2.3", "192.0.2.4", "aa:bb:cc:dd:ee:ff",
                "11:22:33:44:55:66", "12:23:34:45:56:67", "22:33:44:55:66:77"):
        assert raw not in output


@pytest.mark.asyncio
async def test_poll_prints_unknown_for_missing_addresses(monkeypatch, capsys):
    client = SimpleNamespace(
        login=AsyncMock(return_value=True),
        get_device_info=AsyncMock(return_value=SimpleNamespace(
            model="TNA-303", current_version="1.2.3", active_bank=1,
            bank1_version="1.2.3", bank2_version="1.2.2", macs={},
        )),
        get_connected_cpes=AsyncMock(return_value=[SimpleNamespace(ip=None, mac=None)]),
    )
    monkeypatch.setenv("SIXTYOPS_BENCH_AP_IP", "192.0.2.1")
    monkeypatch.setenv("SIXTYOPS_BENCH_AP_USER", "bench")
    monkeypatch.setenv("SIXTYOPS_BENCH_AP_PASS", "secret")
    monkeypatch.setattr("updater.vendors.tachyon.client.TachyonClient", lambda *args: client)

    assert await readonly_poll._poll() == 0

    output = capsys.readouterr().out
    assert "local-poll: ap_mac_eth0_fp=unknown" in output
    assert "local-poll: ap_mac_br0_fp=unknown" in output
    assert "local-poll: cpe_1_ip_fp=unknown mac_fp=unknown" in output


@pytest.mark.asyncio
async def test_poll_prints_unknown_eth0_when_only_br0_is_available(monkeypatch, capsys):
    client = SimpleNamespace(
        login=AsyncMock(return_value=True),
        get_device_info=AsyncMock(return_value=SimpleNamespace(
            model="TNA-303", current_version="1.2.3", active_bank=1,
            bank1_version="1.2.3", bank2_version="1.2.2",
            macs={"br0": "aa:bb:cc:dd:ee:ff"},
        )),
        get_connected_cpes=AsyncMock(return_value=[]),
    )
    monkeypatch.setenv("SIXTYOPS_BENCH_AP_IP", "192.0.2.1")
    monkeypatch.setenv("SIXTYOPS_BENCH_AP_USER", "bench")
    monkeypatch.setenv("SIXTYOPS_BENCH_AP_PASS", "secret")
    monkeypatch.setattr("updater.vendors.tachyon.client.TachyonClient", lambda *args: client)

    assert await readonly_poll._poll() == 0

    output = capsys.readouterr().out
    assert "local-poll: ap_mac_eth0_fp=unknown" in output
    assert f"local-poll: ap_mac_br0_fp={_fp('aa:bb:cc:dd:ee:ff')}" in output
