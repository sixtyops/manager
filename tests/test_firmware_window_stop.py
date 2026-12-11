import asyncio
import hashlib
import sqlite3
from datetime import datetime, timedelta, timezone
from types import SimpleNamespace
from unittest.mock import AsyncMock

import pytest
from fastapi.testclient import TestClient

from updater import app as app_module
from updater import database as db
from updater import rollout_gate
from updater.scheduler import AutoUpdateScheduler


class _DeviceClient:
    calls = {}
    fail_at = None
    connect_calls = {}
    management_after_update = None
    management_before_update = None
    management_new_address_serial = None
    management_new_address_auth = True

    def __init__(self, ip, username, password):
        self.ip = ip
        self.updated = False
        self.calls.setdefault(ip, []).append("client")

    async def connect(self):
        self.calls.setdefault(self.ip, []).append("connect")
        self.connect_calls[self.ip] = self.connect_calls.get(self.ip, 0) + 1
        if (
            self.ip == "192.0.2.1"
            and self.fail_at == "reconnect_error"
            and self.connect_calls[self.ip] == 2
        ):
            raise RuntimeError("reconnect failed")
        if self.ip == "192.0.2.2" and not self.management_new_address_auth:
            return False
        return True

    async def get_connected_cpes(self):
        return []

    async def get_bridge_table(self):
        return []

    async def get_config(self):
        self.calls[self.ip].append("snapshot")
        if self.ip == "192.0.2.1" and self.fail_at == "snapshot":
            raise RuntimeError("snapshot unavailable")
        return {"system": {"name": "test"}}

    async def get_device_info(self):
        management = (
            self.management_after_update if self.updated
            else self.management_before_update
        )
        management = management or {
            "management_vlan_id": 12,
            "management_ip_mode": "static",
            "management_address": "192.0.2.1",
        }
        return SimpleNamespace(
            model="TNA-301",
            serial=(self.management_new_address_serial or "SYNTHETIC-SERIAL")
            if self.ip == "192.0.2.2" else "SYNTHETIC-SERIAL",
            current_version="2.0.0.1" if self.updated else "1.0.0.100",
            ip=management.get("ip", "192.0.2.1"), extra=management,
        )

    def get_hardware_id(self, model):
        return "test-hardware"

    def get_reboot_timeout(self, role):
        return 1

    def get_update_timeout(self, role):
        return 1

    async def reboot(self, timeout):
        self.calls[self.ip].append("pre_reboot")
        return not (self.ip == "192.0.2.1" and self.fail_at == "pre_reboot")

    async def update_firmware(self, *args, **kwargs):
        self.calls[self.ip].append("flash")
        if self.ip == "192.0.2.1" and self.fail_at == "post_flash_timeout":
            raise asyncio.TimeoutError
        if self.ip == "192.0.2.1" and self.fail_at in ("flash", "recovery"):
            error = "Upload failed" if self.fail_at == "flash" else "Device did not come back online"
            return app_module.UpdateResult(ip=self.ip, success=False, error=error)
        self.updated = True
        return app_module.UpdateResult(ip=self.ip, success=True, old_version="1.0.0.100", new_version="2.0.0.1")

    async def run_smoke_tests(self, **kwargs):
        self.calls[self.ip].append("smoke")
        if self.ip == "192.0.2.1" and self.fail_at == "smoke_exception":
            raise RuntimeError("smoke runner failed")
        passed = not (self.ip == "192.0.2.1" and self.fail_at == "smoke")
        checks = [
            {"check": "device_responsive", "passed": passed},
            {"check": "config_intact", "passed": passed},
            {"check": "cpe_connectivity", "passed": passed},
            {"check": "cpe_signal_levels", "passed": passed},
        ]
        return SimpleNamespace(passed=passed, warnings=[] if passed else ["traffic missing"], checks=checks)


class _ManagementDeviceClient(_DeviceClient):
    """Tachyon-like test client that enables management recovery checks."""

    def __init__(self, ip, username, password):
        super().__init__(ip, username, password)
        self._client = SimpleNamespace(ip=ip, _base_url=f"https://{ip}", _token=None)

    async def get_ap_radio_mac(self):
        return "02:00:00:00:00:02"

    async def get_device_info(self):
        info = await super().get_device_info()
        info.mac = "02:00:00:00:00:01"
        return info


def _install_snapshot_store(monkeypatch, *, failure=None):
    snapshots = {}

    def save(ip, _config_json, config_hash, *_args, **_kwargs):
        if failure == "save":
            raise OSError("snapshot storage unavailable")
        snapshot_id = len(snapshots) + 1
        snapshots[snapshot_id] = {
            "id": snapshot_id,
            "ip": ip,
            "config_hash": "wrong-hash" if failure == "readback" else config_hash,
        }
        return snapshot_id

    def read_back(snapshot_id):
        row = snapshots.get(snapshot_id)
        if row:
            _DeviceClient.calls[row["ip"]].append("snapshot_readback")
        return row

    monkeypatch.setattr(db, "save_device_config", save)
    monkeypatch.setattr(db, "get_device_config_by_id", read_back)


@pytest.fixture
def utc_window_clock(monkeypatch):
    """Keep UTC window tests inside their configured 00:00-23:00 window."""
    instant = datetime(2026, 10, 27, 22, 0, tzinfo=timezone.utc)

    class Clock(datetime):
        @classmethod
        def now(cls, tz=None):
            return instant.astimezone(tz) if tz else instant.astimezone().replace(tzinfo=None)

    monkeypatch.setattr(app_module, "datetime", Clock)
    return instant


@pytest.mark.asyncio
@pytest.mark.parametrize(
    "failure, expected_gate",
    [
        ("snapshot", "snapshot"),
        ("pre_reboot", "pre_reboot"),
        ("reconnect_error", "pre_reboot"),
        ("flash", "connecting"),
        ("post_flash_timeout", "connecting"),
        ("recovery", "connecting"),
        ("smoke", "smoke"),
        ("smoke_exception", "smoke"),
    ],
)
async def test_first_device_failure_stops_all_second_device_writes(
    mock_db, monkeypatch, failure, expected_gate
):
    _DeviceClient.calls = {}
    _DeviceClient.connect_calls = {}
    _DeviceClient.fail_at = failure
    monkeypatch.setattr(app_module, "get_driver", lambda _vendor: _DeviceClient)
    monkeypatch.setattr(app_module, "_shutting_down", False)
    _install_snapshot_store(monkeypatch)
    monkeypatch.setattr(db, "save_device_duration", lambda *args, **kwargs: None)
    monkeypatch.setattr(app_module, "broadcast", AsyncMock())
    monkeypatch.setattr(app_module.services, "get_timezone", AsyncMock(return_value="UTC"))
    monkeypatch.setattr(app_module.asyncio, "sleep", AsyncMock())

    job = app_module.UpdateJob(
        job_id=f"test-{failure}",
        device_firmware_map={"192.0.2.1": "/tmp/tna-30x-2.0.0-r1.bin", "192.0.2.2": "/tmp/tna-30x-2.0.0-r1.bin"},
        credentials={"192.0.2.1": ("u", "p"), "192.0.2.2": ("u", "p")},
        device_roles={"192.0.2.1": "ap", "192.0.2.2": "ap"},
        devices={
            "192.0.2.1": app_module.DeviceStatus(ip="192.0.2.1", role="ap", model="TNA-301"),
            "192.0.2.2": app_module.DeviceStatus(ip="192.0.2.2", role="ap", model="TNA-301"),
        },
        bank_mode="one",
        pre_update_reboot=True,
        window_key=("firmware", "2026-10-27"),
        started_at=datetime.now(),
    )

    await app_module.run_update_job(job, concurrency=8)

    assert job.devices["192.0.2.1"].status == "failed", (job.cancel_reason, job.devices["192.0.2.1"].error)
    assert job.devices["192.0.2.2"].status == "cancelled"
    second_device_calls = _DeviceClient.calls.get("192.0.2.2", [])
    assert not {"pre_reboot", "flash"}.intersection(second_device_calls)
    stop = db.get_firmware_window_stop(job.window_key)
    assert stop["device_ip"] == "192.0.2.1"
    assert stop["gate"] == expected_gate
    assert stop["reason"]
    if failure in {"flash", "post_flash_timeout", "recovery", "smoke", "smoke_exception"}:
        first_calls = _DeviceClient.calls["192.0.2.1"]
        assert first_calls.index("snapshot") < first_calls.index("snapshot_readback")
        assert first_calls.index("snapshot_readback") < first_calls.index("pre_reboot")
        assert first_calls.index("snapshot_readback") < first_calls.index("flash")


@pytest.mark.asyncio
@pytest.mark.parametrize("reported_serial", [None, "OTHER-SYNTHETIC-SERIAL"])
async def test_moved_resolved_retry_wrong_serial_stops_scheduled_queue(
    mock_db, monkeypatch, tmp_path, reported_serial, utc_window_clock,
):
    failed_ip, retry_ip, following_ip = "192.0.2.1", "192.0.2.2", "192.0.2.3"
    old_stop = db.stop_firmware_window(
        ("firmware", "2026-10-26"), "old-job", failed_ip, "flash", "Upload failed",
        expected_serial="SYNTHETIC-SERIAL",
    )
    db.resolve_firmware_window_stop(old_stop["id"], "admin", "Recovery verified")
    db.set_setting("schedule_enabled", "true")
    db.set_setting("firmware_window_ramp_minutes", "30")
    monkeypatch.setattr(app_module, "_shutting_down", False)
    monkeypatch.setattr(app_module, "get_driver", lambda _vendor: _MovedRetryClient)
    monkeypatch.setattr(app_module, "broadcast", AsyncMock())
    monkeypatch.setattr(app_module, "_persist_device_result", lambda *args: None)
    guard_time = app_module.datetime.fromtimestamp(utc_window_clock.timestamp(), timezone.utc)
    monkeypatch.setattr(app_module.services, "validate_time_sources", AsyncMock(return_value=(True, guard_time)))
    monkeypatch.setattr(app_module, "_scheduled_action_decision", lambda job: (True, None))
    monkeypatch.setattr(app_module, "_device_needs_update", lambda *args, **kwargs: True)
    monkeypatch.setattr(app_module, "_select_firmware_for_model", lambda model, files: files["tna-30x"])
    monkeypatch.setattr(app_module, "_extract_version_from_filename", lambda name: "2.0.0.1")
    monkeypatch.setattr(app_module, "FIRMWARE_DIR", tmp_path)
    firmware = "tna-30x-2.0.0-r1.bin"
    firmware_bytes = b"synthetic firmware"
    (tmp_path / firmware).write_bytes(firmware_bytes)
    firmware_sha = hashlib.sha256(firmware_bytes).hexdigest()
    db.register_firmware(firmware, sha256=firmware_sha)
    db.record_firmware_window_admission(
        "tna-30x", firmware_sha, ("firmware", "2026-10-27"),
        (utc_window_clock + timedelta(minutes=30)).isoformat(),
    )
    monkeypatch.setattr(db, "get_cpe_by_ip", lambda ip: {
        "ip": ip, "username": "u", "password": "p", "auth_status": "ok",
        "model": "TNA-301", "mac": "02:00:00:00:00:01",
    } if ip in {retry_ip, following_ip} else None)
    monkeypatch.setattr(db, "get_access_point", lambda ip: {
        "ip": "192.0.2.10", "username": "u", "password": "p", "model": "TNA-301",
    })
    monkeypatch.setattr(db, "get_cpes_for_ap", lambda _ip: [])
    scheduler = AutoUpdateScheduler(AsyncMock(), AsyncMock(), utc_clock=lambda: guard_time)
    monkeypatch.setattr(scheduler, "_weather_admission_reason", lambda *_args: None)
    monkeypatch.setattr(scheduler, "on_job_completed", lambda *_args: None)
    monkeypatch.setattr(app_module, "get_scheduler", lambda: scheduler)
    monkeypatch.setattr(app_module, "_spawn_update_job", lambda job, concurrency: None)
    job_id = await app_module._start_scheduled_update(
        ap_ips=[], firmware_file=firmware,
        device_entries=[
            {"ip": retry_ip, "role": "cpe", "parent_ap": "192.0.2.10", "resolved_stop_id": old_stop["id"]},
            {"ip": following_ip, "role": "cpe", "parent_ap": "192.0.2.10"},
        ], window_key=("firmware", "2026-10-27"), start_hour=0, end_hour=23,
        schedule_days=["tue"], schedule_timezone="UTC",
    )
    job = app_module.update_jobs[job_id]
    _MovedRetryClient.reported_serial = reported_serial
    call_log = {}
    monkeypatch.setattr(_MovedRetryClient, "calls", call_log)
    monkeypatch.setattr(_DeviceClient, "calls", call_log)
    await app_module.run_update_job(job, concurrency=1)
    assert job.devices[retry_ip].status == "failed", (
        job.cancel_reason, job.devices[retry_ip].status,
        job.devices[retry_ip].progress_message,
    )
    assert "serial did not match" in job.devices[retry_ip].error
    assert "Firmware writes are stopped" in job.cancel_reason
    assert "device_info" in _MovedRetryClient.calls[retry_ip]
    assert not {"pre_reboot", "flash"}.intersection(_MovedRetryClient.calls[retry_ip])
    assert following_ip not in _MovedRetryClient.calls
    assert job.devices[retry_ip].status == "failed"
    assert job.devices[following_ip].status == "cancelled"
    stop = db.get_firmware_window_stop(job.window_key)
    assert stop["device_ip"] == retry_ip
    assert stop["gate"] == "snapshot"


@pytest.mark.asyncio
@pytest.mark.parametrize("already_target,stale_inventory", [(True, False), (False, False), (False, True)])
async def test_moved_resolved_retry_matching_serial_runs_expected_path(
    mock_db, monkeypatch, tmp_path, utc_window_clock, already_target, stale_inventory,
):
    failed_ip, retry_ip = "192.0.2.1", "192.0.2.2"
    old_stop = db.stop_firmware_window(
        ("firmware", "2026-10-26"), "old-job", failed_ip, "flash", "Upload failed",
        expected_serial="SYNTHETIC-SERIAL",
    )
    db.resolve_firmware_window_stop(old_stop["id"], "admin", "Recovery verified")
    db.set_setting("schedule_enabled", "true")
    monkeypatch.setattr(app_module, "_shutting_down", False)
    monkeypatch.setattr(app_module, "get_driver", lambda _vendor: _MovedRetryClient)
    monkeypatch.setattr(app_module, "broadcast", AsyncMock())
    monkeypatch.setattr(app_module, "_persist_device_result", lambda *args: None)
    monkeypatch.setattr(app_module, "_device_needs_update_for_bank_mode", lambda *args, **kwargs: stale_inventory or not already_target)
    guard_time = app_module.datetime.fromtimestamp(utc_window_clock.timestamp(), timezone.utc)
    monkeypatch.setattr(app_module.services, "validate_time_sources", AsyncMock(return_value=(True, guard_time)))
    monkeypatch.setattr(app_module, "_select_firmware_for_model", lambda model, files: files["tna-30x"])
    monkeypatch.setattr(app_module, "_extract_version_from_filename", lambda name: "2.0.0.1")
    monkeypatch.setattr(app_module, "FIRMWARE_DIR", tmp_path)
    firmware = "tna-30x-2.0.0-r1.bin"
    payload = b"matching synthetic firmware"
    (tmp_path / firmware).write_bytes(payload)
    sha = hashlib.sha256(payload).hexdigest()
    db.register_firmware(firmware, sha256=sha)
    db.record_firmware_window_admission(
        "tna-30x", sha, ("firmware", "2026-10-27"),
        (utc_window_clock + timedelta(minutes=30)).isoformat(),
    )
    monkeypatch.setattr(db, "get_cpe_by_ip", lambda ip: {
        "ip": ip, "username": "u", "password": "p", "auth_status": "ok",
        "model": "TNA-301", "mac": "02:00:00:00:00:01",
        "firmware_version": "2.0.0.1" if already_target else "1.0.0.100",
    } if ip == retry_ip else None)
    monkeypatch.setattr(db, "get_access_point", lambda ip: {
        "ip": "192.0.2.10", "username": "u", "password": "p", "model": "TNA-301",
    })
    monkeypatch.setattr(db, "get_cpes_for_ap", lambda _ip: [])
    scheduler = AutoUpdateScheduler(AsyncMock(), AsyncMock(), utc_clock=lambda: guard_time)
    monkeypatch.setattr(scheduler, "_weather_admission_reason", lambda *_args: None)
    monkeypatch.setattr(scheduler, "on_job_completed", lambda *_args: None)
    monkeypatch.setattr(app_module, "get_scheduler", lambda: scheduler)
    monkeypatch.setattr(app_module, "_spawn_update_job", lambda job, concurrency: None)
    if not already_target:
        _install_snapshot_store(monkeypatch)
    job_id = await app_module._start_scheduled_update(
        ap_ips=[], firmware_file=firmware,
        device_entries=[{
            "ip": retry_ip, "role": "cpe", "parent_ap": "192.0.2.10",
            "resolved_stop_id": old_stop["id"],
            **({"verify_recovery_if_current": True} if already_target else {}),
        }], window_key=("firmware", "2026-10-27"), start_hour=0, end_hour=23,
        schedule_days=["tue"], schedule_timezone="UTC",
    )
    job = app_module.update_jobs[job_id]
    _MovedRetryClient.reported_serial = "SYNTHETIC-SERIAL"
    _MovedRetryClient.reported_version = "2.0.0.1" if already_target or stale_inventory else "1.0.0.100"
    call_log = {}
    monkeypatch.setattr(_MovedRetryClient, "calls", call_log)
    monkeypatch.setattr(_DeviceClient, "calls", call_log)
    await app_module.run_update_job(job, concurrency=1)
    calls = _MovedRetryClient.calls[retry_ip]
    if already_target or stale_inventory:
        assert calls.count("device_info") >= 1
        assert job.devices[retry_ip].status == "success", job.devices[retry_ip].error
        assert not {"snapshot", "pre_reboot", "flash"}.intersection(calls)
    else:
        assert job.devices[retry_ip].status == "success", job.devices[retry_ip].error
        assert calls.count("device_info") >= 2
        assert calls.index("device_info") < calls.index("pre_reboot") < calls.index("flash")
        assert job.recovery_locators[retry_ip]["original_ip"] == retry_ip
        assert "smoke" in calls
        assert failed_ip not in _MovedRetryClient.calls
        history = db.get_device_update_history_by_job(job.job_id)
        assert any(row["ip"] == retry_ip and row["status"] == "success" for row in history)


class _MovedRetryClient(_DeviceClient):
    reported_serial = None
    reported_version = "1.0.0.100"

    @staticmethod
    def get_firmware_type_for_model(model):
        return "tna-30x" if model == "TNA-301" else None

    async def get_device_info(self):
        self.calls[self.ip].append("device_info")
        return SimpleNamespace(
            serial=self.reported_serial,
            current_version="2.0.0.1" if self.updated else self.reported_version,
            model="TNA-301",
        )


@pytest.mark.asyncio
@pytest.mark.parametrize("snapshot_failure", ["save", "readback"])
async def test_snapshot_commit_failure_stops_before_reboot_or_flash(
    mock_db, monkeypatch, snapshot_failure,
):
    _DeviceClient.calls = {}
    _DeviceClient.connect_calls = {}
    _DeviceClient.fail_at = None
    monkeypatch.setattr(app_module, "get_driver", lambda _vendor: _DeviceClient)
    monkeypatch.setattr(app_module, "_shutting_down", False)
    _install_snapshot_store(monkeypatch, failure=snapshot_failure)
    monkeypatch.setattr(db, "save_device_duration", lambda *args, **kwargs: None)
    monkeypatch.setattr(app_module, "broadcast", AsyncMock())
    monkeypatch.setattr(app_module.services, "get_timezone", AsyncMock(return_value="UTC"))
    monkeypatch.setattr(app_module.asyncio, "sleep", AsyncMock())
    ip = "192.0.2.1"
    key = ("firmware", "2026-10-27")
    job = app_module.UpdateJob(
        job_id=f"snapshot-{snapshot_failure}",
        device_firmware_map={ip: "/tmp/tna-30x-2.0.0-r1.bin"},
        credentials={ip: ("u", "p")}, device_roles={ip: "ap"},
        devices={ip: app_module.DeviceStatus(ip=ip, role="ap", model="TNA-301")},
        bank_mode="one", pre_update_reboot=True, window_key=key,
        started_at=datetime.now(),
    )

    await app_module.run_update_job(job, concurrency=1)

    assert job.devices[ip].status == "failed"
    calls = _DeviceClient.calls[ip]
    assert "snapshot" in calls
    assert "pre_reboot" not in calls
    assert "flash" not in calls
    assert "Configuration snapshot failed:" in job.devices[ip].error
    stop = db.get_firmware_window_stop(key)
    assert stop["gate"] == "snapshot"
    assert stop["reason"] == job.devices[ip].error


@pytest.mark.asyncio
async def test_one_bank_job_updates_cpes_before_parent_ap(mock_db, monkeypatch):
    order = []

    async def record_update(job, ip, pass_number=1):
        order.append(ip)
        job.devices[ip].status = "completed"

    monkeypatch.setattr(app_module, "_update_single_device", record_update)
    monkeypatch.setattr(app_module, "broadcast", AsyncMock())
    monkeypatch.setattr(app_module.services, "get_timezone", AsyncMock(return_value="UTC"))
    monkeypatch.setattr(app_module, "_shutting_down", False)
    ap_ip, cpe_ip = "192.0.2.1", "192.0.2.2"
    job = app_module.UpdateJob(
        job_id="one-bank-cpe-order",
        device_firmware_map={ap_ip: "/tmp/fw.bin", cpe_ip: "/tmp/fw.bin"},
        credentials={ap_ip: ("u", "p"), cpe_ip: ("u", "p")},
        device_roles={ap_ip: "ap", cpe_ip: "cpe"},
        device_parent={cpe_ip: ap_ip},
        devices={
            ap_ip: app_module.DeviceStatus(ip=ap_ip, role="ap"),
            cpe_ip: app_module.DeviceStatus(ip=cpe_ip, role="cpe", parent_ap=ap_ip),
        },
        bank_mode="one",
        window_key=("firmware", "2026-10-27"),
        started_at=datetime.now(),
    )

    await app_module.run_update_job(job, concurrency=2)

    assert order == [cpe_ip, ap_ip]


@pytest.mark.asyncio
async def test_history_save_failure_withholds_firmware_confirmation(mock_db, monkeypatch):
    _DeviceClient.calls = {}
    _DeviceClient.connect_calls = {}
    _DeviceClient.fail_at = None
    monkeypatch.setattr(app_module, "get_driver", lambda _vendor: _DeviceClient)
    monkeypatch.setattr(app_module, "_shutting_down", False)
    _install_snapshot_store(monkeypatch)
    monkeypatch.setattr(db, "save_device_duration", lambda *args, **kwargs: None)
    monkeypatch.setattr(db, "save_device_update_history", lambda *args, **kwargs: (_ for _ in ()).throw(OSError("disk full")))
    confirmations = []
    monkeypatch.setattr(db, "mark_device_firmware_confirmed", lambda *args, **kwargs: confirmations.append(args))
    monkeypatch.setattr(app_module, "broadcast", AsyncMock())
    monkeypatch.setattr(app_module.services, "get_timezone", AsyncMock(return_value="UTC"))
    monkeypatch.setattr(app_module.asyncio, "sleep", AsyncMock())
    ip = "192.0.2.1"
    job = app_module.UpdateJob(
        job_id="history-save-failure",
        device_firmware_map={ip: "/tmp/tna-30x-2.0.0-r1.bin"},
        credentials={ip: ("u", "p")}, device_roles={ip: "ap"},
        devices={ip: app_module.DeviceStatus(ip=ip, role="ap", model="TNA-301")},
        bank_mode="one", pre_update_reboot=True,
        window_key=("firmware", "2026-10-27"),
        started_at=datetime.now(),
    )

    await app_module.run_update_job(job, concurrency=1)

    assert confirmations == []
    assert job.devices[ip].status == "failed"
    stop = db.get_firmware_window_stop(job.window_key)
    assert stop["gate"] == "recovery_evidence"


@pytest.mark.asyncio
async def test_unexpected_device_task_error_stops_window_before_next_device(tmp_path, monkeypatch):
    db_path = tmp_path / "unexpected-device-error.sqlite"
    monkeypatch.setattr(db, "DB_PATH", db_path)
    db.init_db()
    _DeviceClient.calls = {}
    _DeviceClient.connect_calls = {}
    _DeviceClient.fail_at = None
    monkeypatch.setattr(app_module, "get_driver", lambda _vendor: _DeviceClient)
    monkeypatch.setattr(app_module, "_shutting_down", False)
    _install_snapshot_store(monkeypatch)
    monkeypatch.setattr(db, "save_device_duration", lambda *args, **kwargs: None)
    monkeypatch.setattr(app_module, "broadcast", AsyncMock())
    monkeypatch.setattr(app_module.services, "get_timezone", AsyncMock(return_value="UTC"))
    monkeypatch.setattr(app_module.asyncio, "sleep", AsyncMock())

    original_update = app_module._update_single_device
    attempted = []

    async def raise_for_first_device(job, ip, pass_number=1):
        attempted.append(ip)
        if ip == "192.0.2.1":
            raise RuntimeError("unexpected device task failure")
        await original_update(job, ip, pass_number=pass_number)

    monkeypatch.setattr(app_module, "_update_single_device", raise_for_first_device)
    window_key = ("firmware", "2026-10-27")
    job = app_module.UpdateJob(
        job_id="test-unexpected-device-error",
        device_firmware_map={"192.0.2.1": "/tmp/tna-30x-2.0.0-r1.bin", "192.0.2.2": "/tmp/tna-30x-2.0.0-r1.bin"},
        credentials={"192.0.2.1": ("u", "p"), "192.0.2.2": ("u", "p")},
        device_roles={"192.0.2.1": "ap", "192.0.2.2": "ap"},
        devices={
            "192.0.2.1": app_module.DeviceStatus(ip="192.0.2.1", role="ap", model="TNA-301"),
            "192.0.2.2": app_module.DeviceStatus(ip="192.0.2.2", role="ap", model="TNA-301"),
        },
        bank_mode="one",
        pre_update_reboot=True,
        window_key=window_key,
        started_at=datetime.now(),
    )

    await app_module.run_update_job(job, concurrency=8)

    assert job.devices["192.0.2.1"].status == "failed"
    assert job.devices["192.0.2.2"].status == "cancelled"
    assert attempted == ["192.0.2.1"]
    second_device_calls = _DeviceClient.calls.get("192.0.2.2", [])
    assert not {"pre_reboot", "flash"}.intersection(second_device_calls)
    with sqlite3.connect(db_path) as reopened:
        row = reopened.execute(
            "SELECT device_ip, gate, reason FROM firmware_window_stops"
        ).fetchone()
    assert row == ("192.0.2.1", "update", "Internal device task error: unexpected device task failure")


def test_stopped_window_blocks_device_action_and_resolution_does_not_reopen_it(mock_db, monkeypatch):
    key = ("firmware", "2026-10-27")
    db.stop_firmware_window(key, "old-job", "192.0.2.1", "flash", "Upload failed")
    assert db.get_firmware_window_stop(key)["reason"] == "Upload failed"
    with pytest.raises(app_module.HTTPException):
        app_module._check_firmware_window_admission(key)

    job = app_module.UpdateJob(
        job_id="new-job", devices={"192.0.2.2": app_module.DeviceStatus(ip="192.0.2.2")},
        window_key=key,
    )
    monkeypatch.setattr(app_module, "broadcast", AsyncMock())
    asyncio.run(app_module._update_single_device(job, "192.0.2.2"))
    assert job.devices["192.0.2.2"].status == "cancelled"

    stop = db.get_firmware_window_stop(key)
    db.resolve_firmware_window_stop(stop["id"], "admin", "Bench device passed the recovery check")
    with pytest.raises(app_module.HTTPException):
        app_module._check_firmware_window_admission(key)
    app_module._check_firmware_window_admission(("firmware", "2026-10-28"))


@pytest.mark.asyncio
@pytest.mark.parametrize("cutoff_checks, expected_reboot", [((20, 0), False), ((20, 20, 0), True)])
async def test_queue_cutoff_blocks_before_start_but_finishes_started_device(mock_db, monkeypatch, cutoff_checks, expected_reboot):
    db.set_setting("schedule_enabled", "true")
    _DeviceClient.calls = {}
    _DeviceClient.fail_at = None
    monkeypatch.setattr(app_module, "get_driver", lambda _vendor: _DeviceClient)
    monkeypatch.setattr(app_module, "_shutting_down", False)
    _install_snapshot_store(monkeypatch)
    monkeypatch.setattr(app_module, "broadcast", AsyncMock())
    monkeypatch.setattr(app_module.services, "get_timezone", AsyncMock(return_value="UTC"))
    monkeypatch.setattr(app_module.asyncio, "sleep", AsyncMock())
    cutoff_checks_iter = iter(cutoff_checks)
    monkeypatch.setattr(app_module, "_minutes_until_window_end", lambda *args: next(cutoff_checks_iter))
    monkeypatch.setattr(rollout_gate, "firmware_window_key", lambda *args: ("firmware", "2026-10-27"))
    job = app_module.UpdateJob(
        job_id="cutoff", device_firmware_map={"192.0.2.1": "/tmp/tna-30x-2.0.0-r1.bin"},
        credentials={"192.0.2.1": ("u", "p")}, device_roles={"192.0.2.1": "ap"},
        devices={"192.0.2.1": app_module.DeviceStatus(ip="192.0.2.1", role="ap", model="TNA-301")},
        is_scheduled=True, start_hour=0, end_hour=23,
        schedule_days=["mon", "tue", "wed", "thu", "fri", "sat", "sun"],
        schedule_timezone="UTC", window_key=("firmware", "2026-10-27"),
    )

    await app_module._update_single_device(job, "192.0.2.1")

    assert ("pre_reboot" in _DeviceClient.calls["192.0.2.1"]) is expected_reboot
    if expected_reboot:
        assert job.devices["192.0.2.1"].status == "success"
        assert "flash" in _DeviceClient.calls["192.0.2.1"]
    else:
        assert job.devices["192.0.2.1"].status == "pending"
        assert "retry next window" in job.devices["192.0.2.1"].progress_message
        assert "flash" not in _DeviceClient.calls["192.0.2.1"]


@pytest.mark.asyncio
@pytest.mark.parametrize("smoke_failure", [False, True])
async def test_resolved_failure_on_target_runs_read_only_recovery(smoke_failure, mock_db, monkeypatch):
    class CurrentTargetClient(_DeviceClient):
        def __init__(self, ip, username, password):
            super().__init__(ip, username, password)
            self.updated = True

    ip = "192.0.2.1"
    window_key = ("firmware", "2026-10-28")
    db.stop_firmware_window(
        ("firmware", "2026-10-27"), "old-job", ip, "recovery",
        "Device did not return", expected_serial="SYNTHETIC-SERIAL",
    )
    old_stop = db.get_firmware_window_stop(("firmware", "2026-10-27"))
    db.resolve_firmware_window_stop(old_stop["id"], "admin", "Device is on target")
    db.set_setting("schedule_enabled", "true")
    _DeviceClient.calls = {}
    _DeviceClient.connect_calls = {}
    _DeviceClient.fail_at = "smoke" if smoke_failure else None
    monkeypatch.setattr(app_module, "_shutting_down", False)
    monkeypatch.setattr(app_module, "get_driver", lambda _vendor: CurrentTargetClient)
    monkeypatch.setattr(app_module, "broadcast", AsyncMock())
    monkeypatch.setattr(app_module, "_persist_device_result", lambda *args: None)
    job = app_module.UpdateJob(
        job_id="recovery", device_firmware_map={ip: "/tmp/tna-30x-2.0.0-r1.bin"},
        credentials={ip: ("user", "pass")}, device_roles={ip: "ap"},
        devices={ip: app_module.DeviceStatus(ip=ip, role="ap", model="TNA-301")},
        device_order=[ip], recovery_only_devices={ip}, window_key=window_key,
    )

    await app_module._update_single_device(job, ip)

    assert "flash" not in _DeviceClient.calls[ip]
    assert "pre_reboot" not in _DeviceClient.calls[ip]
    assert "smoke" in _DeviceClient.calls[ip]
    if smoke_failure:
        assert job.devices[ip].status == "failed"
        assert db.get_firmware_window_stop(window_key)["device_ip"] == ip
    else:
        assert job.devices[ip].status == "success"
        assert db.get_firmware_window_stop(window_key) is None


@pytest.mark.asyncio
@pytest.mark.parametrize("reported_serial", [None, "OTHER-SERIAL"])
async def test_resolved_failure_recovery_requires_saved_serial(
    reported_serial, mock_db, monkeypatch,
):
    class WrongIdentityClient(_DeviceClient):
        async def get_device_info(self):
            info = await super().get_device_info()
            info.serial = reported_serial
            return info

    ip = "192.0.2.1"
    prior = db.stop_firmware_window(
        ("firmware", "2026-10-27"), "old-job", ip, "recovery",
        "Device did not return", expected_serial="SYNTHETIC-SERIAL",
    )
    db.resolve_firmware_window_stop(prior["id"], "admin", "Device is on target")
    db.set_setting("schedule_enabled", "true")
    _DeviceClient.calls = {}
    _DeviceClient.connect_calls = {}
    monkeypatch.setattr(app_module, "_shutting_down", False)
    monkeypatch.setattr(app_module, "get_driver", lambda _vendor: WrongIdentityClient)
    monkeypatch.setattr(app_module, "broadcast", AsyncMock())
    monkeypatch.setattr(app_module, "_persist_device_result", lambda *args: None)
    job = app_module.UpdateJob(
        job_id="wrong-recovery-identity",
        device_firmware_map={ip: "/tmp/tna-30x-2.0.0-r1.bin"},
        credentials={ip: ("user", "pass")}, device_roles={ip: "ap"},
        devices={ip: app_module.DeviceStatus(ip=ip, role="ap", model="TNA-301")},
        device_order=[ip], recovery_only_devices={ip},
        window_key=("firmware", "2026-10-28"),
    )

    await app_module._update_single_device(job, ip)

    assert job.devices[ip].status == "failed"
    assert "Expected serial did not match" in job.devices[ip].error
    assert "smoke" not in _DeviceClient.calls[ip]
    assert db.get_firmware_window_stop(job.window_key)["device_ip"] == ip


def test_restart_routes_keep_failed_window_closed_and_record_resolution(tmp_path, monkeypatch):
    db_path = tmp_path / "restart.sqlite"
    monkeypatch.setattr(db, "DB_PATH", db_path)
    db.init_db()
    failed_key = ("firmware", "2026-10-27")
    next_key = ("firmware", "2026-10-28")
    db.stop_firmware_window(failed_key, "old-job", "192.0.2.1", "flash", "Upload failed")

    # Database helpers open fresh connections, as they do after a process restart.
    with db.get_db() as reopened:
        assert reopened.execute("SELECT window_key FROM firmware_window_stops").fetchone()[0] == '["firmware","2026-10-27"]'

    rollout_id = db.create_rollout("firmware.bin")
    db.pause_rollout(rollout_id, "test pause")
    expires = (datetime.now() + timedelta(hours=1)).isoformat()
    with db.get_db() as conn:
        conn.execute("INSERT OR IGNORE INTO users (username, role, auth_method) VALUES (?, ?, ?)", ("admin", "admin", "local"))
        conn.execute(
            "INSERT INTO sessions (session_id, username, ip_address, expires_at) VALUES (?, ?, ?, ?)",
            ("restart-session", "admin", "127.0.0.1", expires),
        )
    client = TestClient(app_module.app, headers={"Origin": "http://testserver"})
    client.cookies.set("session_id", "restart-session")
    monkeypatch.setattr(rollout_gate, "firmware_window_key", lambda settings, now=None: failed_key)

    resume = client.post(f"/api/rollout/{rollout_id}/resume")
    manual = client.post("/api/start-update", data={
        "firmware_file": "missing.bin", "device_type": "ap", "ip_list": "192.0.2.2",
    })
    assert resume.status_code == 404
    assert manual.status_code == 409
    with pytest.raises(RuntimeError, match="Upload failed"):
        asyncio.run(app_module._start_scheduled_update(
            ap_ips=["192.0.2.2"], firmware_file="missing.bin", start_hour=1,
            end_hour=2, schedule_days=["tue"], schedule_timezone="UTC", window_key=failed_key,
        ))

    stop_id = db.get_firmware_window_stop(failed_key)["id"]
    db.set_setting("timezone", "UTC")
    monkeypatch.setattr(rollout_gate, "firmware_window_key", lambda settings, now=None: next_key)
    resolved = client.post(f"/api/firmware-window-stops/{stop_id}/resolve", data={
        "resolution": "Bench recovery verified",
    })
    assert resolved.status_code == 200
    record = db.get_firmware_window_stop(failed_key)
    assert record["resolved_by"] == "admin"
    assert record["resolution"] == "Bench recovery verified"
    assert record["resolved_at"]
    with pytest.raises(app_module.HTTPException):
        app_module._check_firmware_window_admission(failed_key)


@pytest.mark.parametrize(
    "case,stored_key,current_key,expected_status",
    [
        ("same window", '["firmware","2026-10-27"]', ("firmware", "2026-10-27"), 409),
        ("earlier window", '["firmware","2026-10-28"]', ("firmware", "2026-10-27"), 409),
        ("later window", '["firmware","2026-10-26"]', ("firmware", "2026-10-27"), 200),
        ("legacy key", '"2026-10-26"', ("firmware", "2026-10-27"), 409),
        ("malformed key", '["firmware","not-a-date"]', ("firmware", "2026-10-27"), 409),
        # A window that starts on Oct 26 and ends on Oct 27 keeps the Oct 26
        # identity after midnight, so it is still the stopped window.
        ("same window after midnight", '["firmware","2026-10-26"]', ("firmware", "2026-10-26"), 409),
    ],
)
def test_configured_stop_resolution_requires_a_later_parsed_window(
    monkeypatch, case, stored_key, current_key, expected_status,
):
    stop_id = 12
    resolved = {"id": stop_id, "resolved_at": "now"}
    monkeypatch.setattr(db, "get_unresolved_firmware_window_stops", lambda: [{"id": stop_id, "window_key": stored_key}])
    monkeypatch.setattr(db, "get_all_settings", lambda: {"timezone": "UTC"})
    monkeypatch.setattr(rollout_gate, "firmware_window_key", lambda _settings, now=None: current_key)
    monkeypatch.setattr(db, "resolve_firmware_window_stop", lambda *args: resolved)
    monkeypatch.setattr(db, "log_audit", lambda *args: None)

    if expected_status == 409:
        with pytest.raises(app_module.HTTPException) as error:
            asyncio.run(app_module.resolve_firmware_window_stop_api(
                stop_id, "Recovery verified", {"username": "admin"},
            ))
        assert error.value.status_code == expected_status, case
    else:
        result = asyncio.run(app_module.resolve_firmware_window_stop_api(
            stop_id, "Recovery verified", {"username": "admin"},
        ))
        assert result == resolved, case


@pytest.mark.asyncio
async def test_manual_local_day_stop_survives_reopen_and_blocks_manual_routes(
    tmp_path, monkeypatch, utc_window_clock,
):
    db_path = tmp_path / "manual-local-day.sqlite"
    monkeypatch.setattr(db, "DB_PATH", db_path)
    db.init_db()
    db.set_settings({
        "schedule_days": "",
        "schedule_start_hour": "0",
        "schedule_end_hour": "1",
        "schedule_timezone": "UTC",
    })
    _DeviceClient.calls = {}
    _DeviceClient.fail_at = "flash"
    monkeypatch.setattr(app_module, "get_driver", lambda _vendor: _DeviceClient)
    monkeypatch.setattr(app_module, "_shutting_down", False)
    _install_snapshot_store(monkeypatch)
    monkeypatch.setattr(db, "save_device_duration", lambda *args, **kwargs: None)
    monkeypatch.setattr(app_module, "broadcast", AsyncMock())
    monkeypatch.setattr(app_module.services, "get_timezone", AsyncMock(return_value="UTC"))
    monkeypatch.setattr(app_module.asyncio, "sleep", AsyncMock())
    assert rollout_gate.firmware_window_key(db.get_all_settings()) is None
    failed_key = app_module._manual_firmware_window_key()
    assert failed_key[0] == "manual"

    job = app_module.UpdateJob(
        job_id="manual-local-day-failure",
        device_firmware_map={"192.0.2.1": "/tmp/tna-30x-2.0.0-r1.bin"},
        credentials={"192.0.2.1": ("u", "p")},
        device_roles={"192.0.2.1": "ap"},
        devices={"192.0.2.1": app_module.DeviceStatus(ip="192.0.2.1", role="ap", model="TNA-301")},
        window_key=failed_key,
        started_at=datetime.now(),
    )
    await app_module.run_update_job(job, concurrency=1)
    assert job.devices["192.0.2.1"].status == "failed"
    _DeviceClient.fail_at = None

    # Read the stop through a new database connection, as after a process restart.
    with db.get_db() as reopened:
        assert reopened.execute("SELECT window_key FROM firmware_window_stops").fetchone()[0] == '["manual","2026-10-27"]'

    expires = (datetime.now() + timedelta(hours=1)).isoformat()
    with db.get_db() as conn:
        conn.execute("INSERT OR IGNORE INTO users (username, role, auth_method) VALUES (?, ?, ?)", ("admin", "admin", "local"))
        conn.execute(
            "INSERT INTO sessions (session_id, username, ip_address, expires_at) VALUES (?, ?, ?, ?)",
            ("manual-local-day-session", "admin", "127.0.0.1", expires),
        )
    client = TestClient(app_module.app, headers={"Origin": "http://testserver"})
    client.cookies.set("session_id", "manual-local-day-session")

    start_update = client.post("/api/start-update", data={
        "firmware_file": "missing.bin", "device_type": "ap", "ip_list": "192.0.2.2",
    })
    assert start_update.status_code == 409

    stop_id = db.get_firmware_window_stop(failed_key)["id"]
    same_day_resolution = client.post(f"/api/firmware-window-stops/{stop_id}/resolve", data={
        "resolution": "Same-day retry must stay blocked",
    })
    assert same_day_resolution.status_code == 409

    next_day = datetime.fromisoformat(failed_key[1]) + timedelta(days=1)

    class NextDayDateTime(datetime):
        @classmethod
        def now(cls, tz=None):
            value = next_day.replace(hour=12, minute=0, second=0, microsecond=0)
            return value.replace(tzinfo=tz) if tz else value

    monkeypatch.setattr(app_module, "datetime", NextDayDateTime)
    resolved = client.post(f"/api/firmware-window-stops/{stop_id}/resolve", data={
        "resolution": "Bench recovery verified",
    })
    assert resolved.status_code == 200
    record = db.get_firmware_window_stop(failed_key)
    assert record["resolved_by"] == "admin"
    assert record["resolved_at"]
    assert app_module._manual_firmware_window_key() != failed_key
    app_module._check_firmware_window_admission(app_module._manual_firmware_window_key())
    assert client.post("/api/start-update", data={
        "firmware_file": "missing.bin", "device_type": "ap", "ip_list": "192.0.2.2",
    }).status_code == 400


def test_resolving_manual_stop_does_not_clear_configured_window_stop(mock_db):
    db.set_settings({
        "schedule_days": "",
        "schedule_start_hour": "0",
        "schedule_end_hour": "1",
        "schedule_timezone": "UTC",
    })
    today = datetime.now().astimezone().date()
    manual_key = ("manual", (today - timedelta(days=1)).isoformat())
    configured_key = ("firmware", (today - timedelta(days=2)).isoformat())
    manual_stop = db.stop_firmware_window(manual_key, "manual-job", "192.0.2.2", "flash", "Upload failed")
    configured_stop = db.stop_firmware_window(
        configured_key, "scheduled-job", "192.0.2.1", "flash", "Upload failed",
    )
    expires = (datetime.now() + timedelta(hours=1)).isoformat()
    with db.get_db() as conn:
        conn.execute("INSERT OR IGNORE INTO users (username, role, auth_method) VALUES (?, ?, ?)", ("admin", "admin", "local"))
        conn.execute(
            "INSERT INTO sessions (session_id, username, ip_address, expires_at) VALUES (?, ?, ?, ?)",
            ("unrelated-configured-stop-session", "admin", "127.0.0.1", expires),
        )
    client = TestClient(app_module.app, headers={"Origin": "http://testserver"})
    client.cookies.set("session_id", "unrelated-configured-stop-session")

    response = client.post(f"/api/firmware-window-stops/{manual_stop['id']}/resolve", data={
        "resolution": "Manual device recovery was verified",
    })

    assert response.status_code == 200
    assert db.get_firmware_window_stop(manual_key)["resolved_at"]
    assert db.get_firmware_window_stop(configured_key)["resolved_at"] is None
    assert db.get_firmware_window_stop(configured_key)["id"] == configured_stop["id"]


def test_manual_fallback_admission_is_blocked_by_configured_window_stop(mock_db, monkeypatch):
    configured_key = ("firmware", "2026-10-27")
    local_day_key = ("manual", "2026-10-27")
    db.stop_firmware_window(configured_key, "scheduled-job", "192.0.2.1", "flash", "Upload failed")
    monkeypatch.setattr(rollout_gate, "firmware_window_key", lambda *args: None)
    monkeypatch.setattr(app_module, "_manual_firmware_window_key", lambda now=None, **kwargs: local_day_key)

    manual_key = rollout_gate.firmware_window_key(db.get_all_settings()) or app_module._manual_firmware_window_key()
    assert manual_key == local_day_key
    assert manual_key != configured_key

    expires = (datetime.now() + timedelta(hours=1)).isoformat()
    with db.get_db() as conn:
        conn.execute("INSERT OR IGNORE INTO users (username, role, auth_method) VALUES (?, ?, ?)", ("admin", "admin", "local"))
        conn.execute(
            "INSERT INTO sessions (session_id, username, ip_address, expires_at) VALUES (?, ?, ?, ?)",
            ("configured-stop-session", "admin", "127.0.0.1", expires),
        )
    client = TestClient(app_module.app, headers={"Origin": "http://testserver"})
    client.cookies.set("session_id", "configured-stop-session")

    response = client.post("/api/start-update", data={
        "firmware_file": "missing.bin", "device_type": "ap", "ip_list": "192.0.2.2",
    })

    assert response.status_code == 409
    assert "failure resolution" in response.text
    assert db.get_firmware_window_stop(configured_key)["reason"] == "Upload failed"


@pytest.mark.asyncio
async def test_manual_fallback_job_does_not_bypass_scheduled_queue_auto_update(
    mock_db, monkeypatch, utc_window_clock,
):
    db.set_setting("schedule_enabled", "true")
    db.set_setting("schedule_timezone", "UTC")
    settings = {
        "schedule_days": "mon,tue,wed,thu,fri,sat,sun",
        "schedule_start_hour": 0,
        "schedule_end_hour": 23,
        "schedule_timezone": "UTC",
    }
    now = utc_window_clock
    configured_key = rollout_gate.firmware_window_key(settings, now)
    assert configured_key is not None

    _DeviceClient.calls = {}
    _DeviceClient.fail_at = None
    monkeypatch.setattr(app_module, "get_driver", lambda _vendor: _DeviceClient)
    monkeypatch.setattr(app_module, "_shutting_down", False)
    _install_snapshot_store(monkeypatch)
    monkeypatch.setattr(db, "save_device_duration", lambda *args, **kwargs: None)
    monkeypatch.setattr(app_module, "broadcast", AsyncMock())
    monkeypatch.setattr(app_module.services, "get_timezone", AsyncMock(return_value="UTC"))
    monkeypatch.setattr(app_module.asyncio, "sleep", AsyncMock())

    with monkeypatch.context() as manual_path:
        manual_path.setattr(rollout_gate, "firmware_window_key", lambda *args: None)
        manual_key = rollout_gate.firmware_window_key(db.get_all_settings()) or app_module._manual_firmware_window_key(now)
        assert manual_key[0] == "manual"
        assert manual_key != configured_key
        manual_job = app_module.UpdateJob(
            job_id="manual-fallback-before-rollout",
            device_firmware_map={"192.0.2.1": "/tmp/tna-30x-2.0.0-r1.bin"},
            credentials={"192.0.2.1": ("u", "p")},
            device_roles={"192.0.2.1": "ap"},
            devices={"192.0.2.1": app_module.DeviceStatus(ip="192.0.2.1", role="ap", model="TNA-301")},
            window_key=manual_key,
            started_at=datetime.now(),
        )
        await app_module.run_update_job(manual_job, concurrency=1)

    assert manual_job.devices["192.0.2.1"].status == "success"

    firmware = "tna-30x-1.2.3-r123.bin"
    db.set_settings({
        "schedule_enabled": "true",
        "timezone": "UTC",
        "schedule_days": settings["schedule_days"],
        "schedule_start_hour": "0",
        "schedule_end_hour": "23",
        "selected_firmware_30x": firmware,
        "weather_check_enabled": "false",
        "firmware_canary_hold_days": "0",
    })
    rollout_id = db.create_rollout(firmware)

    from updater.scheduler import AutoUpdateScheduler

    start_update = AsyncMock()
    scheduler = AutoUpdateScheduler(AsyncMock(), start_update)
    monkeypatch.setattr(app_module.services, "validate_time_sources", AsyncMock(return_value=(True, now)))
    monkeypatch.setattr(scheduler, "_firmware_changed", lambda *args: False)
    monkeypatch.setattr(scheduler, "_held_families", lambda *args: (set(), {}))

    await scheduler._check_and_run()

    assert db.get_active_rollout()["id"] == rollout_id
    assert db.get_active_rollout()["status"] == "active"
    start_update.assert_not_awaited()
    assert scheduler._state == "blocked_all_current"


def test_window_key_stays_constant_across_midnight():
    schedule = {
        "schedule_days": "mon",
        "schedule_start_hour": 23,
        "schedule_end_hour": 2,
        "schedule_timezone": "UTC",
    }
    before_midnight = rollout_gate.firmware_window_key(schedule, datetime.fromisoformat("2026-10-26T23:30:00+00:00"))
    after_midnight = rollout_gate.firmware_window_key(schedule, datetime.fromisoformat("2026-10-27T01:30:00+00:00"))
    assert before_midnight == after_midnight == ("firmware", "2026-10-26")


@pytest.mark.asyncio
@pytest.mark.parametrize("boundary", ["pre_reboot", "flash"])
@pytest.mark.parametrize("closure", ["auto_update", "window"])
@pytest.mark.parametrize("scheduled", [True, False])
async def test_current_admission_after_connect_blocks_scheduled_writes(
    mock_db, monkeypatch, boundary, closure, scheduled,
):
    db.set_setting("schedule_enabled", "true")
    state = {"closed": False}
    _DeviceClient.calls = {}
    _DeviceClient.connect_calls = {}
    _DeviceClient.fail_at = None

    class ClosingClient(_DeviceClient):
        async def connect(self):
            result = await super().connect()
            state["closed"] = True
            if closure == "auto_update":
                db.set_setting("schedule_enabled", "false")
            return result

    monkeypatch.setattr(app_module, "get_driver", lambda _vendor: ClosingClient)
    monkeypatch.setattr(app_module, "_shutting_down", False)
    _install_snapshot_store(monkeypatch)
    monkeypatch.setattr(db, "save_device_duration", lambda *args, **kwargs: None)
    monkeypatch.setattr(app_module, "broadcast", AsyncMock())
    monkeypatch.setattr(app_module.services, "get_timezone", AsyncMock(return_value="UTC"))
    monkeypatch.setattr(app_module.asyncio, "sleep", AsyncMock())
    monkeypatch.setattr(app_module, "_minutes_until_window_end", lambda *args: 60)
    key = ("firmware", "2026-10-27")
    monkeypatch.setattr(
        rollout_gate, "firmware_window_key",
        lambda *args: None if closure == "window" and state["closed"] else key,
    )
    job = app_module.UpdateJob(
        job_id="admission-closes-during-connect",
        device_firmware_map={"192.0.2.1": "/tmp/tna-30x-2.0.0-r1.bin"},
        credentials={"192.0.2.1": ("u", "p")}, device_roles={"192.0.2.1": "ap"},
        devices={"192.0.2.1": app_module.DeviceStatus(ip="192.0.2.1", role="ap", model="TNA-301")},
        is_scheduled=scheduled, pre_update_reboot=boundary == "pre_reboot",
        start_hour=0, end_hour=23, schedule_days=["tue"],
        schedule_timezone="UTC", window_key=key,
    )

    await app_module._update_single_device(job, "192.0.2.1")

    calls = _DeviceClient.calls["192.0.2.1"]
    assert "connect" in calls
    assert (boundary in calls) is not scheduled
    assert ("flash" in calls) is not scheduled
    if scheduled:
        assert job.devices["192.0.2.1"].status == ("cancelled" if closure == "auto_update" else "pending")
        assert job.cancelled is (closure == "auto_update")
    else:
        assert job.devices["192.0.2.1"].status == "success"


@pytest.mark.asyncio
@pytest.mark.parametrize("closure", ["cutoff", "auto_update", "window_stop"])
async def test_driver_login_keeps_active_device_running_past_cutoff_but_honors_other_gates(
    mock_db, monkeypatch, closure,
):
    db.set_setting("schedule_enabled", "true")
    key = ("firmware", "2026-10-27")
    state = {"minutes_until_end": 60}

    class SlowLoginClient(_DeviceClient):
        async def update_firmware(self, *args, admission_check=None, **kwargs):
            self.calls[self.ip].append("driver_login")
            await asyncio.sleep(0)
            if closure == "cutoff":
                state["minutes_until_end"] = 0
            elif closure == "auto_update":
                db.set_setting("schedule_enabled", "false")
            else:
                app_module._stop_firmware_window(
                    job, "192.0.2.2", "upload", "Another device failed",
                )

            admitted, reason = admission_check()
            if not admitted:
                return app_module.UpdateResult(ip=self.ip, success=False, error=reason)

            self.calls[self.ip].append("upload")
            admitted, reason = admission_check()
            if not admitted:
                return app_module.UpdateResult(ip=self.ip, success=False, error=reason)

            self.calls[self.ip].append("trigger")
            self.updated = True
            return app_module.UpdateResult(
                ip=self.ip, success=True, old_version="1.0.0.100",
                new_version="2.0.0.1",
            )

    _DeviceClient.calls = {}
    _DeviceClient.connect_calls = {}
    _DeviceClient.fail_at = None
    monkeypatch.setattr(app_module, "get_driver", lambda _vendor: SlowLoginClient)
    monkeypatch.setattr(app_module, "_shutting_down", False)
    monkeypatch.setattr(app_module, "broadcast", AsyncMock())
    monkeypatch.setattr(app_module, "_minutes_until_window_end", lambda *args: state["minutes_until_end"])
    monkeypatch.setattr(rollout_gate, "firmware_window_key", lambda *args: key)
    job = app_module.UpdateJob(
        job_id=f"driver-login-{closure}",
        device_firmware_map={"192.0.2.1": "/tmp/tna-30x-2.0.0-r1.bin"},
        credentials={"192.0.2.1": ("u", "p")},
        device_roles={"192.0.2.1": "ap"},
        devices={"192.0.2.1": app_module.DeviceStatus(ip="192.0.2.1", role="ap", model="TNA-301")},
        is_scheduled=True, start_hour=0, end_hour=23, schedule_days=["tue"],
        schedule_timezone="UTC", window_key=key, pre_update_reboot=False,
    )

    await app_module._update_single_device(job, "192.0.2.1")

    calls = _DeviceClient.calls["192.0.2.1"]
    assert "driver_login" in calls
    if closure == "cutoff":
        assert "upload" in calls
        assert "trigger" in calls
        assert job.devices["192.0.2.1"].status == "success"
        assert db.get_firmware_window_stop(key) is None
    else:
        assert "upload" not in calls
        assert "trigger" not in calls
    if closure == "auto_update":
        assert job.devices["192.0.2.1"].status == "pending"
        assert job.devices["192.0.2.1"].error is None
        assert db.get_firmware_window_stop(key) is None
    elif closure == "window_stop":
        assert job.devices["192.0.2.1"].status == "cancelled"
        stop = db.get_firmware_window_stop(key)
        assert stop["device_ip"] == "192.0.2.2"


@pytest.mark.asyncio
async def test_driver_login_device_failure_still_stops_window(mock_db, monkeypatch, utc_window_clock):
    key = ("firmware", "2026-10-27")
    db.set_setting("schedule_enabled", "true")

    class FailedUpdateClient(_DeviceClient):
        async def update_firmware(self, _path, progress, **kwargs):
            progress(self.ip, "Uploading firmware...")
            return app_module.UpdateResult(ip=self.ip, success=False, error="Upload failed")

    monkeypatch.setattr(app_module, "get_driver", lambda _vendor: FailedUpdateClient)
    monkeypatch.setattr(app_module, "_shutting_down", False)
    monkeypatch.setattr(app_module, "broadcast", AsyncMock())
    monkeypatch.setattr(rollout_gate, "firmware_window_key", lambda *args: key)
    job = app_module.UpdateJob(
        job_id="driver-login-real-failure",
        device_firmware_map={"192.0.2.1": "/tmp/tna-30x-2.0.0-r1.bin"},
        credentials={"192.0.2.1": ("u", "p")},
        device_roles={"192.0.2.1": "ap"},
        devices={"192.0.2.1": app_module.DeviceStatus(ip="192.0.2.1", role="ap")},
        is_scheduled=True, start_hour=0, end_hour=23, schedule_days=["tue"],
        schedule_timezone="UTC", window_key=key, pre_update_reboot=False,
    )

    await app_module._update_single_device(job, "192.0.2.1")

    assert job.devices["192.0.2.1"].status == "failed"
    stop = db.get_firmware_window_stop(key)
    assert stop["device_ip"] == "192.0.2.1"
    assert stop["reason"] == "Upload failed"


@pytest.mark.asyncio
@pytest.mark.parametrize(("after", "expected_reason"), [
    ({"management_vlan_id": 12, "management_ip_mode": "static", "management_address": "192.0.2.1"}, None),
    ({"management_vlan_id": 12, "management_ip_mode": "dhcp", "management_address": "192.0.2.2"},
     "Management address was not confirmed by AP recovery"),
    ({"management_vlan_id": 20, "management_ip_mode": "static", "management_address": "192.0.2.1"},
     "management VLAN changed from 12 to 20 after update"),
    ({"management_vlan_id": 20, "management_ip_mode": "dhcp", "management_address": "192.0.2.1"},
     "management VLAN changed from 12 to 20 after update"),
    ({"management_vlan_id": 12, "management_ip_mode": "dhcp", "management_address": "192.0.2.1"},
     "management IP mode changed from static to dhcp after update"),
    ({"management_vlan_id": 12, "management_ip_mode": "static", "management_address": "192.0.2.2"},
     "management address changed after update"),
    ({"management_vlan_id": 12, "management_ip_mode": "unknown", "management_address": "192.0.2.1"},
     "management IP mode is unavailable after update"),
    ({"management_vlan_id": None, "management_ip_mode": "static", "management_address": "192.0.2.1"},
     "management VLAN is unavailable after update"),
    ({"management_vlan_id": 12, "management_ip_mode": "static", "management_address": None, "ip": None},
     "management address is unavailable after update"),
])
async def test_changed_management_settings_stop_firmware_window(
    mock_db, monkeypatch, utc_window_clock, after, expected_reason,
):
    db.upsert_device("192.0.2.1", "ap", "u", "p")
    key = ("firmware", "2026-10-27")
    db.set_setting("schedule_enabled", "true")
    _DeviceClient.calls = {}
    _DeviceClient.connect_calls = {}
    _DeviceClient.fail_at = None
    _DeviceClient.management_new_address_serial = None
    _DeviceClient.management_new_address_auth = True
    _DeviceClient.management_after_update = after
    _DeviceClient.management_before_update = (
        {"management_vlan_id": 12, "management_ip_mode": "dhcp", "management_address": "192.0.2.1"}
        if after.get("management_ip_mode") == "dhcp" and (
            expected_reason is None or expected_reason == "Management address was not confirmed by AP recovery")
        else None
    )
    monkeypatch.setattr(app_module, "get_driver", lambda _vendor: _ManagementDeviceClient)
    monkeypatch.setattr(app_module, "_shutting_down", False)
    monkeypatch.setattr(app_module, "broadcast", AsyncMock())
    monkeypatch.setattr(rollout_gate, "firmware_window_key", lambda *args: key)
    job = app_module.UpdateJob(
        job_id="management-change",
        device_firmware_map={"192.0.2.1": "/tmp/tna-30x-2.0.0-r1.bin"},
        credentials={"192.0.2.1": ("u", "p")}, device_roles={"192.0.2.1": "ap"},
        devices={"192.0.2.1": app_module.DeviceStatus(ip="192.0.2.1", role="ap")},
        is_scheduled=True, start_hour=0, end_hour=23, schedule_days=["tue"],
        schedule_timezone="UTC", window_key=key, pre_update_reboot=False,
    )

    await app_module._update_single_device(job, "192.0.2.1", pass_number=2)

    stop = db.get_firmware_window_stop(key)
    assert "flash" in _ManagementDeviceClient.calls["192.0.2.1"]
    if expected_reason is None:
        assert job.devices["192.0.2.1"].status == "success"
        assert stop is None
        if after["management_address"] == "192.0.2.2":
            assert _DeviceClient.connect_calls["192.0.2.2"] == 1
    else:
        assert job.devices["192.0.2.1"].status == "failed"
        assert expected_reason in stop["reason"]
    _DeviceClient.management_after_update = None
    _DeviceClient.management_before_update = None


@pytest.mark.asyncio
@pytest.mark.parametrize(
    ("new_address_serial", "new_address_auth", "expected_reason"),
    [
        ("OTHER-SERIAL", True, "Expected serial did not match at the new management address"),
        (None, False, "Authentication failed at the new management address"),
    ],
)
async def test_changed_dhcp_address_without_recovery_callback_is_rejected(
    mock_db, monkeypatch, utc_window_clock,
    new_address_serial, new_address_auth, expected_reason,
):
    db.upsert_device("192.0.2.1", "ap", "u", "p")
    key = ("firmware", "2026-10-27")
    db.set_setting("schedule_enabled", "true")
    _DeviceClient.calls = {}
    _DeviceClient.connect_calls = {}
    _DeviceClient.fail_at = None
    _DeviceClient.management_new_address_serial = new_address_serial
    _DeviceClient.management_new_address_auth = new_address_auth
    _DeviceClient.management_after_update = {
        "management_vlan_id": 12,
        "management_ip_mode": "dhcp",
        "management_address": "192.0.2.2",
    }
    _DeviceClient.management_before_update = {
        "management_vlan_id": 12,
        "management_ip_mode": "dhcp",
        "management_address": "192.0.2.1",
    }
    monkeypatch.setattr(app_module, "get_driver", lambda _vendor: _ManagementDeviceClient)
    monkeypatch.setattr(app_module, "_shutting_down", False)
    monkeypatch.setattr(app_module, "broadcast", AsyncMock())
    monkeypatch.setattr(rollout_gate, "firmware_window_key", lambda *args: key)
    job = app_module.UpdateJob(
        job_id="management-new-address-identity",
        device_firmware_map={"192.0.2.1": "/tmp/tna-30x-2.0.0-r1.bin"},
        credentials={"192.0.2.1": ("u", "p")},
        device_roles={"192.0.2.1": "ap"},
        devices={"192.0.2.1": app_module.DeviceStatus(ip="192.0.2.1", role="ap")},
        is_scheduled=True, start_hour=0, end_hour=23, schedule_days=["tue"],
        schedule_timezone="UTC", window_key=key, pre_update_reboot=False,
    )

    await app_module._update_single_device(job, "192.0.2.1", pass_number=2)

    stop = db.get_firmware_window_stop(key)
    assert job.devices["192.0.2.1"].status == "failed"
    assert "Management address was not confirmed by AP recovery" in stop["reason"]
    assert "192.0.2.2" not in _DeviceClient.connect_calls
    _DeviceClient.management_after_update = None
    _DeviceClient.management_before_update = None
    _DeviceClient.management_new_address_serial = None
    _DeviceClient.management_new_address_auth = True


@pytest.mark.asyncio
async def test_unreachable_ap_stop_records_pre_update_management_settings(
    mock_db, monkeypatch, utc_window_clock,
):
    db.upsert_device("192.0.2.1", "ap", "u", "p")
    key = ("firmware", "2026-10-27")
    db.set_setting("schedule_enabled", "true")
    _DeviceClient.calls = {}
    _DeviceClient.connect_calls = {}
    _DeviceClient.fail_at = "recovery"
    _DeviceClient.management_after_update = None
    monkeypatch.setattr(app_module, "get_driver", lambda _vendor: _ManagementDeviceClient)
    monkeypatch.setattr(app_module, "_shutting_down", False)
    monkeypatch.setattr(app_module, "broadcast", AsyncMock())
    monkeypatch.setattr(rollout_gate, "firmware_window_key", lambda *args: key)
    job = app_module.UpdateJob(
        job_id="management-no-return",
        device_firmware_map={"192.0.2.1": "/tmp/tna-30x-2.0.0-r1.bin"},
        credentials={"192.0.2.1": ("u", "p")}, device_roles={"192.0.2.1": "ap"},
        devices={"192.0.2.1": app_module.DeviceStatus(ip="192.0.2.1", role="ap")},
        is_scheduled=True, start_hour=0, end_hour=23, schedule_days=["tue"],
        schedule_timezone="UTC", window_key=key, pre_update_reboot=False,
    )

    await app_module._update_single_device(job, "192.0.2.1", pass_number=2)

    stop = db.get_firmware_window_stop(key)
    assert stop["reason"] == (
        "Device did not return on its management address after update; "
        "pre-update management VLAN 12, IP mode static"
    )
    assert "192.0.2.1" not in stop["reason"]


@pytest.mark.asyncio
async def test_recovery_callback_timeout_stop_records_pre_update_management_settings(
    mock_db, monkeypatch, utc_window_clock,
):
    async def timeout(self, *args, **kwargs):
        return app_module.UpdateResult(
            ip=self.ip, success=False, error="Recovery callback timed out",
        )

    monkeypatch.setattr(_ManagementDeviceClient, "update_firmware", timeout)
    await test_unreachable_ap_stop_records_pre_update_management_settings(
        mock_db, monkeypatch, utc_window_clock,
    )


@pytest.mark.asyncio
async def test_post_flash_auth_failure_stop_records_pre_update_management_settings(
    mock_db, monkeypatch, utc_window_clock,
):
    async def update_firmware(self, *args, **kwargs):
        self.updated = True
        return app_module.UpdateResult(
            ip=self.ip, success=True, old_version="1.0.0.100", new_version="2.0.0.1",
        )

    async def connect(self):
        return not self.updated

    monkeypatch.setattr(_ManagementDeviceClient, "update_firmware", update_firmware)
    monkeypatch.setattr(_ManagementDeviceClient, "connect", connect)
    await test_unreachable_ap_stop_records_pre_update_management_settings(
        mock_db, monkeypatch, utc_window_clock,
    )


@pytest.mark.asyncio
async def test_auto_window_cache_resolution_and_expiry(monkeypatch):
    from updater import services

    monkeypatch.setattr(services, "_location_cache", {})
    monkeypatch.setattr(services, "_location_cache_times", {})
    lookup = AsyncMock(return_value={"timezone": "America/Chicago"})
    monkeypatch.setattr(services, "get_location_from_ip", lookup)
    settings = {"schedule_days": "wed", "schedule_start_hour": 16,
                "schedule_end_hour": 17, "timezone": "auto"}
    now = datetime.fromisoformat("2026-11-18T22:30:00+00:00")
    assert rollout_gate.firmware_window_key(settings, now) is None
    lookup.assert_not_awaited()
    await services.get_timezone()
    assert rollout_gate.firmware_window_key(settings, now) == ("firmware", "2026-11-18")
    services._location_cache_times[services._RESOLVED_TIMEZONE_KEY] -= services._LOCATION_CACHE_TTL
    assert rollout_gate.firmware_window_key(settings, now) is None
    lookup.return_value = {"timezone": "Invalid/Zone"}
    with pytest.raises(KeyError):
        await services.get_timezone()
    assert rollout_gate.firmware_window_key(settings, now) is None
    lookup.return_value = None
    await services.get_timezone()
    assert rollout_gate.firmware_window_key(settings, now) == ("firmware", "2026-11-18")


@pytest.mark.parametrize("zone,now,expected", [
    ("America/Chicago", "2026-11-18T22:30:00+00:00", "2026-11-18"),
    ("America/Chicago", "2026-11-18T16:30:00", "2026-11-18"),
    ("auto", "2026-11-18T22:30:00", "2026-11-18"),
    ("auto", "2026-11-18T16:30:00", None),
    ("UTC", "2026-11-18T22:30:00+00:00", None),
    ("Invalid/Zone", "2026-11-18T22:30:00+00:00", None),
])
def test_window_zone_precedence_and_naive_contract(monkeypatch, zone, now, expected):
    import os
    import time

    monkeypatch.setattr(app_module.services, "get_cached_timezone", lambda: "America/Chicago")
    previous = os.environ.get("TZ")
    monkeypatch.setenv("TZ", "UTC")
    time.tzset()
    try:
        settings = {"schedule_days": "wed", "schedule_start_hour": 16,
                    "schedule_end_hour": 17, "timezone": "America/Chicago",
                    "schedule_timezone": zone}
        key = rollout_gate.firmware_window_key(settings, datetime.fromisoformat(now))
        assert key == (("firmware", expected) if expected else None)
    finally:
        if previous is None:
            os.environ.pop("TZ", None)
        else:
            os.environ["TZ"] = previous
        time.tzset()


@pytest.mark.parametrize("instant", ["2026-11-01T06:30:00+00:00", "2026-11-01T07:30:00+00:00"])
def test_auto_overnight_dst_keeps_start_day(monkeypatch, instant):
    monkeypatch.setattr(app_module.services, "get_cached_timezone", lambda: "America/Chicago")
    settings = {"schedule_days": "sat", "schedule_start_hour": 23,
                "schedule_end_hour": 2, "timezone": "auto"}
    assert rollout_gate.firmware_window_key(settings, datetime.fromisoformat(instant)) == (
        "firmware", "2026-10-31"
    )


@pytest.mark.parametrize("zone", [None, "auto", "America/Chicago"])
def test_window_current_clock_uses_resolved_zone(monkeypatch, zone):
    monkeypatch.setattr(app_module.services, "get_cached_timezone", lambda: "America/Chicago")

    class Clock(datetime):
        @classmethod
        def now(cls, tz=None):
            assert str(tz) == "America/Chicago"
            return datetime.fromisoformat("2026-11-18T22:30:00+00:00").astimezone(tz)

    monkeypatch.setattr(rollout_gate, "datetime", Clock)
    settings = {"schedule_days": "wed", "schedule_start_hour": 16,
                "schedule_end_hour": 17, "timezone": zone}
    assert rollout_gate.firmware_window_key(settings) == ("firmware", "2026-11-18")


@pytest.mark.parametrize(
    "instant,start,end,expected_status",
    [
        ("2026-10-27T18:00:00+00:00", 3, 4, 200),  # Later day, outside hours.
        ("2026-10-26T08:30:00+00:00", 3, 4, 409),  # Same window in Chicago.
        ("2026-10-26T18:00:00+00:00", 3, 4, 409),  # Same local day after hours.
        ("2026-10-27T01:00:00+00:00", 3, 4, 409),  # UTC tomorrow, Chicago today.
        ("2026-10-27T06:30:00+00:00", 23, 2, 409),  # Overnight tail.
        ("2026-10-27T07:00:00+00:00", 23, 2, 200),  # Overnight window ended.
        ("2026-10-28T04:30:00+00:00", 23, 2, 200),  # Later window start.
    ],
)
@pytest.mark.parametrize("zone_setting", ["auto", "America/Chicago"])
def test_firmware_stop_resolution_uses_local_day_and_preserves_stopped_window(
    mock_db, monkeypatch, instant, start, end, expected_status, zone_setting,
):
    db.set_settings({
        "timezone": zone_setting,
        "schedule_days": "mon,tue,wed,thu,fri,sat,sun",
        "schedule_start_hour": str(start),
        "schedule_end_hour": str(end),
    })
    monkeypatch.setattr(app_module.services, "get_cached_timezone", lambda: "America/Chicago")
    captured = datetime.fromisoformat(instant)

    class Clock(datetime):
        @classmethod
        def now(cls, tz=None):
            return captured.astimezone(tz)

    monkeypatch.setattr(app_module, "datetime", Clock)
    failed_key = ("firmware", "2026-10-26")
    stop = db.stop_firmware_window(failed_key, "old-job", "192.0.2.1", "flash", "Upload failed")
    if expected_status == 409:
        with pytest.raises(app_module.HTTPException) as error:
            asyncio.run(app_module.resolve_firmware_window_stop_api(
                stop["id"], "Recovery verified", {"username": "operator"},
            ))
        assert error.value.status_code == 409
        assert db.get_firmware_window_stop(failed_key)["resolved_at"] is None
    else:
        asyncio.run(app_module.resolve_firmware_window_stop_api(
            stop["id"], "  Recovery verified  ", {"username": "operator"},
        ))
        record = db.get_firmware_window_stop(failed_key)
        assert record["resolved_at"]
        assert record["resolved_by"] == "operator"
        assert record["resolution"] == "Recovery verified"
        with pytest.raises(app_module.HTTPException):
            app_module._check_firmware_window_admission(failed_key)

    with db.get_db() as conn:
        audits = conn.execute(
            "SELECT * FROM audit_log WHERE action = 'firmware.window_stop.resolve'",
        ).fetchall()
    assert len(audits) == (1 if expected_status == 200 else 0)


@pytest.mark.parametrize("stop_day,expected_status", [("2026-11-17", 200), ("2026-11-18", 409)])
def test_firmware_stop_resolution_detects_timezone_with_scheduling_disabled(
    operator_client, monkeypatch, stop_day, expected_status,
):
    db.set_settings({
        "timezone": "auto",
        "schedule_enabled": "false",
        "schedule_days": "mon,tue,wed,thu,fri,sat,sun",
        "schedule_start_hour": "3",
        "schedule_end_hour": "4",
    })
    services = app_module.services
    monkeypatch.setattr(services, "_location_cache", {})
    monkeypatch.setattr(services, "_location_cache_times", {})
    lookup = AsyncMock(return_value={"timezone": "America/Chicago"})
    monkeypatch.setattr(services, "get_location_from_ip", lookup)
    instant = datetime(2026, 11, 19, 0, 22, tzinfo=timezone.utc)

    class Clock(datetime):
        @classmethod
        def now(cls, tz=None):
            return instant.astimezone(tz) if tz else instant.astimezone().replace(tzinfo=None)

    monkeypatch.setattr(app_module, "datetime", Clock)
    failed_key = ("firmware", stop_day)
    stop = db.stop_firmware_window(failed_key, "old-job", "192.0.2.1", "flash", "Upload failed")

    response = operator_client.post(
        f"/api/firmware-window-stops/{stop['id']}/resolve",
        data={"resolution": "Recovery verified"},
    )

    assert response.status_code == expected_status, response.text
    lookup.assert_awaited_once()
    assert bool(db.get_firmware_window_stop(failed_key)["resolved_at"]) == (expected_status == 200)
    if expected_status == 409:
        assert response.json()["detail"] == "This maintenance window is stopped and cannot be resumed"


@pytest.mark.parametrize("zone", [None, "Invalid/Zone"])
def test_firmware_stop_resolution_rejects_unavailable_zone(mock_db, monkeypatch, zone):
    db.set_setting("timezone", "auto")
    services = app_module.services
    if zone is None:
        monkeypatch.setattr(services, "get_timezone", AsyncMock(return_value=None))
    else:
        monkeypatch.setattr(services, "get_cached_timezone", lambda: None)
        monkeypatch.setattr(services, "get_location_from_ip", AsyncMock(return_value={"timezone": zone}))
    failed_key = ("firmware", "2026-10-26")
    stop = db.stop_firmware_window(failed_key, "old-job", "192.0.2.1", "flash", "Upload failed")
    with pytest.raises(app_module.HTTPException) as error:
        asyncio.run(app_module.resolve_firmware_window_stop_api(
            stop["id"], "Recovery verified", {"username": "admin"},
        ))
    assert error.value.status_code == 409
    assert "timezone" in error.value.detail
    assert db.get_firmware_window_stop(failed_key)["resolved_at"] is None


@pytest.mark.parametrize("schedule", ["firmware", "manual"])
def test_stop_resolution_rejects_empty_text(mock_db, schedule):
    failed_key = (schedule, "2026-10-26")
    stop = db.stop_firmware_window(failed_key, "old-job", "192.0.2.1", "flash", "Upload failed")
    with pytest.raises(app_module.HTTPException) as error:
        asyncio.run(app_module.resolve_firmware_window_stop_api(
            stop["id"], "   ", {"username": "admin"},
        ))
    assert error.value.status_code == 400
    assert db.get_firmware_window_stop(failed_key)["resolved_at"] is None


@pytest.mark.parametrize("zone_setting", [None, "auto", "America/Chicago"])
@pytest.mark.asyncio
async def test_manual_stop_uses_chicago_day_until_local_midnight(
    mock_db, monkeypatch, zone_setting,
):
    db.set_settings({"timezone": zone_setting or "", "schedule_days": ""})
    services = app_module.services
    monkeypatch.setattr(services, "_location_cache", {})
    monkeypatch.setattr(services, "_location_cache_times", {})
    lookup = AsyncMock(return_value={"timezone": "America/Chicago"})
    monkeypatch.setattr(services, "get_location_from_ip", lookup)
    instant = datetime.fromisoformat("2026-11-19T00:59:00+00:00")

    class Clock(datetime):
        @classmethod
        def now(cls, tz=None):
            assert tz is not None
            return instant.astimezone(tz)

    monkeypatch.setattr(app_module, "datetime", Clock)
    key = await app_module._manual_update_window_key()
    assert key == ("manual", "2026-11-18")
    stop = db.stop_firmware_window(key, "manual-job", "192.0.2.1", "flash", "Upload failed")
    for timestamp in ("2026-11-19T00:59:00+00:00", "2026-11-19T05:59:59+00:00"):
        instant = datetime.fromisoformat(timestamp)
        with pytest.raises(app_module.HTTPException) as error:
            await app_module.resolve_firmware_window_stop_api(
                stop["id"], "Recovery verified", {"username": "operator"},
            )
        assert error.value.status_code == 409
        assert db.get_firmware_window_stop(key)["resolved_at"] is None
    instant = datetime.fromisoformat("2026-11-19T06:00:00+00:00")
    await app_module.resolve_firmware_window_stop_api(
        stop["id"], "Recovery verified", {"username": "operator"},
    )
    assert db.get_firmware_window_stop(key)["resolved_at"]
    with pytest.raises(app_module.HTTPException):
        app_module._check_firmware_window_admission(key)
    if zone_setting == "America/Chicago":
        lookup.assert_not_awaited()
    else:
        lookup.assert_awaited_once()


@pytest.mark.parametrize("zone", [None, "Invalid/Zone"])
@pytest.mark.asyncio
async def test_manual_zone_unavailable_rejects_admission_and_resolution(mock_db, monkeypatch, zone):
    db.set_settings({"timezone": "auto", "schedule_days": ""})
    monkeypatch.setattr(app_module.services, "get_cached_timezone", lambda: None)
    monkeypatch.setattr(app_module.services, "get_timezone", AsyncMock(return_value=zone))
    key = ("manual", "2026-11-18")
    stop = db.stop_firmware_window(key, "manual-job", "192.0.2.1", "flash", "Upload failed")
    for action in (
        lambda: app_module._manual_update_window_key(),
        lambda: app_module.resolve_firmware_window_stop_api(
            stop["id"], "Recovery verified", {"username": "operator"},
        ),
    ):
        with pytest.raises(app_module.HTTPException) as error:
            await action()
        assert error.value.status_code == 409
        assert "timezone" in error.value.detail
    with pytest.raises(app_module.HTTPException):
        app_module._manual_firmware_window_key()
    assert db.get_firmware_window_stop(key)["resolved_at"] is None


@pytest.mark.parametrize("settings,expected", [
    ({"timezone": "UTC"}, "2026-11-19"),
    ({"timezone": "UTC", "schedule_timezone": "America/Chicago"}, "2026-11-18"),
    ({"timezone": "auto"}, "2026-11-18"),
])
def test_manual_key_converts_aware_time_and_honors_explicit_zone(monkeypatch, settings, expected):
    monkeypatch.setattr(app_module.services, "get_cached_timezone", lambda: "America/Chicago")
    now = datetime.fromisoformat("2026-11-19T00:59:00+00:00")
    assert app_module._manual_firmware_window_key(now, settings=settings) == ("manual", expected)
