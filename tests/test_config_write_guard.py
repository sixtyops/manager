"""Verify config containment with the production safety capability."""

import asyncio
import json
from html.parser import HTMLParser
from pathlib import Path
import re
import shutil
import subprocess
from datetime import datetime, timedelta, timezone
from unittest.mock import AsyncMock, MagicMock

import pytest

from updater import app as app_module, config_write_guard, database as db
from updater.poller import NetworkPoller
from tests.test_config_push import push_db, _create_template


@pytest.fixture
def device_client(monkeypatch):
    monkeypatch.setattr(app_module, "_config_push_jobs", {})
    monkeypatch.setattr(app_module, "_config_pushing_ips", set())
    client = MagicMock()
    client.login = AsyncMock(return_value=True)
    client.connect = AsyncMock(return_value=True)
    client.get_config = AsyncMock(return_value={"services": {"snmp": {"community": "old"}}})
    client.apply_config = AsyncMock(return_value={"success": True})
    client.get_hardware_id.return_value = "tn-110"
    monkeypatch.setattr(app_module, "TachyonClient", lambda *a, **kw: client)
    monkeypatch.setattr("updater.poller.get_driver", lambda vendor: lambda *a, **kw: client)
    monkeypatch.setattr(app_module, "broadcast", AsyncMock())
    return client


def targets():
    return [{"ip": "10.0.0.1", "role": "ap", "username": "admin", "password": "pass", "model": None}]


def templates():
    return [{"id": 1, "name": "SNMP", "fragment": {"services": {"snmp": {"community": "new"}}}}]


@pytest.mark.asyncio
@pytest.mark.asyncio
@pytest.mark.parametrize("catchup", [False, True])
async def test_scheduled_and_catchup_keep_polling_without_enforcement(push_db, device_client, monkeypatch, catchup):
    db.set_setting("config_auto_enforce", "true")
    db.set_setting("config_poll_enabled", "true")
    db.set_setting("timezone", "UTC")
    db.set_setting("config_enforce_hour", str(datetime.now(timezone.utc).hour))
    poller = NetworkPoller()
    poller._last_config_poll_hydrated = True
    poller._last_config_poll = datetime.now() - timedelta(hours=30) if catchup else None
    poller.poll_all_configs = AsyncMock()
    enforce = AsyncMock(wraps=poller._auto_enforce_compliance)
    monkeypatch.setattr(poller, "_auto_enforce_compliance", enforce)
    await poller._maybe_poll_configs()
    poller.poll_all_configs.assert_awaited_once()
    enforce.assert_not_called()
    device_client.apply_config.assert_not_called()
    assert db.get_setting("config_auto_enforce") == "true"


@pytest.mark.asyncio
async def test_direct_enforcement_and_rollback_make_zero_applies(push_db, device_client):
    db.set_setting("config_auto_enforce", "true")
    poller = NetworkPoller()
    await poller._auto_enforce_compliance()
    await poller._run_enforce_phases()
    result = await poller._enforce_device("10.0.0.1", "ap", [], "canary", asyncio.Semaphore(1))
    assert result[0] is False
    assert await poller._auto_rollback_device("10.0.0.1", "ap", 1) is False
    device_client.apply_config.assert_not_called()


def test_enforcement_status_explains_safety_pause(operator_client, push_db):
    db.set_setting("config_auto_enforce", "true")
    response = operator_client.get("/api/config-enforce/status")
    assert response.status_code == 200
    assert response.json()["enabled"] is False
    assert response.json()["paused_for_safety"] is True
    assert response.json()["pause_reason"] == config_write_guard.CONFIG_WRITES_PAUSED_REASON


@pytest.mark.asyncio
@pytest.mark.parametrize("count", [1, 2])
async def test_manual_push_applies_to_selected_devices(push_db, device_client, count):
    devices = targets()
    if count == 2:
        devices.append({**devices[0], "ip": "10.0.1.1", "role": "switch"})
    job = {"cancelled": False, "success": 0, "failed": 0, "skipped": 0, "total": count, "done": False}
    await app_module._run_config_push("manual-test", devices, templates(), job)
    assert job["success"] == count
    assert device_client.apply_config.await_count == count * 2
    assert sum(not call.kwargs.get("dry_run", False) for call in device_client.apply_config.await_args_list) == count


@pytest.mark.asyncio
async def test_manual_push_skips_legacy_radius_template(push_db, device_client):
    device = targets()
    radius = [{
        "id": 9, "name": "Legacy RADIUS", "category": "radius",
        "fragment": {"system": {"auth": {"radius": {"secret": "stored"}}}},
    }]
    job = {"cancelled": False, "success": 0, "failed": 0, "skipped": 0, "total": 1, "done": False}
    await app_module._run_config_push("manual-radius", device, radius, job)
    assert job["skipped"] == 1
    device_client.apply_config.assert_not_awaited()


@pytest.mark.asyncio
async def test_auto_enforce_skips_legacy_radius_template(push_db, device_client):
    poller = NetworkPoller()
    radius = [{
        "id": 9, "name": "Legacy RADIUS", "category": "radius",
        "config_fragment": {"system": {"auth": {"radius": {"secret": "stored"}}}},
    }]
    result = await poller._enforce_device(
        "10.0.0.1", "ap", radius, "canary", asyncio.Semaphore(1)
    )
    assert result[0] is True
    device_client.apply_config.assert_not_awaited()


def test_manual_push_route_still_accepts(operator_client, push_db, device_client):
    tid = _create_template(push_db, "Manual SNMP", {"services": {"snmp": {"community": "new"}}})
    response = operator_client.post("/api/config-push", json={"template_ids": [tid], "targets": [{"type": "ap", "ip": "10.0.0.1"}]})
    assert response.status_code == 200, response.text


def test_manual_restore_still_applies(operator_client, push_db, device_client, monkeypatch):
    monkeypatch.setattr(app_module, "get_poller", lambda: None)
    snapshot_id = db.get_latest_device_config("10.0.0.1")["id"]
    response = operator_client.post("/api/config-push/rollback/10.0.0.1", json={"config_id": snapshot_id})
    assert response.status_code == 200, response.text
    device_client.apply_config.assert_any_await({"services": {"snmp": {"community": "old"}}})


@pytest.mark.asyncio
@pytest.mark.parametrize("path", ["enforce", "rollback"])
async def test_pause_after_dry_run_stops_next_apply(push_db, device_client, monkeypatch, path):
    allowed = True
    monkeypatch.setattr(config_write_guard, "automatic_config_writes_allowed", lambda: allowed)

    async def dry_run_then_pause(*args, **kwargs):
        nonlocal allowed
        assert kwargs.get("dry_run") is True
        allowed = False
        return {"success": True}

    device_client.apply_config.side_effect = dry_run_then_pause
    poller = NetworkPoller()
    if path == "enforce":
        await poller._enforce_device("10.0.0.1", "ap", [{"id": 1, "config_fragment": {}}], "canary", asyncio.Semaphore(1))
    else:
        await poller._auto_rollback_device("10.0.0.1", "ap", db.get_latest_device_config("10.0.0.1")["id"])
    device_client.apply_config.assert_awaited_once()


@pytest.mark.asyncio
async def test_queued_enforcement_checks_guard_after_capacity(push_db, device_client, monkeypatch):
    allowed = True
    monkeypatch.setattr(config_write_guard, "automatic_config_writes_allowed", lambda: allowed)
    sem = asyncio.Semaphore(0)
    task = asyncio.create_task(NetworkPoller()._enforce_device("10.0.0.1", "ap", [], "canary", sem))
    await asyncio.sleep(0)
    allowed = False
    sem.release()
    assert (await asyncio.wait_for(task, timeout=2))[0] is False
    device_client.apply_config.assert_not_called()


@pytest.mark.asyncio
@pytest.mark.parametrize("path", ["enforce", "rollback"])
async def test_submitted_automatic_apply_records_success_after_pause(push_db, device_client, monkeypatch, path):
    allowed = True
    monkeypatch.setattr(config_write_guard, "automatic_config_writes_allowed", lambda: allowed)

    async def apply_then_pause(*args, **kwargs):
        nonlocal allowed
        if not kwargs.get("dry_run"):
            allowed = False
        return {"success": True}

    device_client.apply_config.side_effect = apply_then_pause
    poller = NetworkPoller()
    if path == "enforce":
        result = await poller._enforce_device("10.0.0.1", "ap", [{"id": 1, "config_fragment": {}}], "canary", asyncio.Semaphore(1))
        assert result[0] is True
    else:
        assert await poller._auto_rollback_device("10.0.0.1", "ap", db.get_latest_device_config("10.0.0.1")["id"]) is True
    assert db.get_config_enforce_log(ip="10.0.0.1")[0]["status"] == "success"
    assert device_client.apply_config.await_count == 2


def test_ui_shows_safety_pause_and_retains_stop(operator_client, push_db):
    response = operator_client.get("/")
    assert response.status_code == 200
    assert "Auto-enforce paused for safety" in response.text
    assert 'id="configAutoEnforceToggle" type="button" disabled' in response.text
    assert 'id="configPushRolloutPhases"' not in response.text
    assert '/api/config-push/rollout' not in response.text


@pytest.mark.parametrize("role", ["operator", "admin", "viewer"])
@pytest.mark.parametrize("order", ["role-first", "status-first", "status-error"])
def test_safety_toggle_stays_disabled_through_role_and_status_init(role, order):
    node = shutil.which("node")
    if not node:
        pytest.skip("Node.js is required to execute the shipped UI handlers")
    source = (Path(__file__).resolve().parents[1] / "updater/templates/monitor.html").read_text()

    class ToggleParser(HTMLParser):
        attrs = None

        def handle_starttag(self, tag, attrs):
            if tag == "button" and dict(attrs).get("id") == "configAutoEnforceToggle":
                self.attrs = dict(attrs)

    parser = ToggleParser()
    parser.feed(source)
    assert parser.attrs is not None
    functions = []
    for name in ["applyRoleVisibility", "loadEnforceStatus", "toggleConfigAutoEnforce"]:
        match = re.search(r"        (?:async )?function " + name + r"\([^\n]*\) \{\n.*?\n        \}", source, re.S)
        assert match, name
        functions.append(match.group())
    script = r'''
const assert = require('node:assert/strict'), vm = require('node:vm');
const [source, attrs, role, order] = JSON.parse(require('node:fs').readFileSync(0, 'utf8'));
const dataset = {};
for (const [key, value] of Object.entries(attrs)) {
    if (key.startsWith('data-')) dataset[key.slice(5).replace(/-([a-z])/g, (_, c) => c.toUpperCase())] = value;
}
const calls = [], messages = [];
const toggle = {disabled: Object.hasOwn(attrs, 'disabled'), dataset, style: {},
    classList: {add(){}, remove(){}},
    setAttribute(key, value){ if (key === 'disabled') this.disabled = true; },
    removeAttribute(key){ if (key === 'disabled') this.disabled = false; }};
const context = {currentUserRole: role, console,
    document: {body: {classList: {add(){}}},
        getElementById: id => id === 'configAutoEnforceToggle' ? toggle : null,
        querySelectorAll: selector => {
            const attribute = selector.slice(1, -1);
            return Object.hasOwn(attrs, attribute) ? [toggle] : [];
        }},
    setToggleActive(element, active){ element.active = active; },
    updateEnforceStatusUI(){}, showToast: text => messages.push(text),
    showConfirmDialog: async () => { throw new Error('Safety pause must precede confirmation'); },
    fetch: async (url, options) => {
        calls.push({url, method: options?.method || 'GET'});
        if (order === 'status-error') throw new Error('Synthetic status failure');
        return {ok: true, json: async () => ({enabled: false, paused_for_safety: true})};
    }};
vm.createContext(context);
vm.runInContext(source, context);
(async () => {
    assert.equal(toggle.disabled, true);
    await context.toggleConfigAutoEnforce(true);
    assert.equal(toggle.disabled, true);
    assert.equal(calls.length, 0);
    const steps = order === 'role-first'
        ? [() => context.applyRoleVisibility(), () => context.loadEnforceStatus()]
        : [() => context.loadEnforceStatus(), () => context.applyRoleVisibility()];
    for (const step of steps) {
        await step();
        assert.equal(toggle.disabled, true, `${role}: ${order}`);
        await context.toggleConfigAutoEnforce(true);
        assert.equal(toggle.disabled, true);
        assert.equal(toggle.active, false);
    }
    assert.deepEqual(calls.map(call => call.method), ['GET']);
    assert.ok(messages.every(text => text.includes('paused for safety')));
    assert.ok(!messages.includes('Auto-enforce enabled'));
})().catch(error => {console.error(error); process.exitCode = 1;});
'''
    result = subprocess.run([node, "-e", script], input=json.dumps([
        "\n".join(functions), parser.attrs, role, order,
    ]), text=True, capture_output=True, timeout=15)
    assert result.returncode == 0, result.stderr
