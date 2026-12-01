"""Execute the schedule status renderer with Auto-Update and failure stops."""

import json
import os
from pathlib import Path
import re
import shutil
import subprocess

import pytest


TEMPLATE = Path(__file__).resolve().parents[1] / "updater/templates/monitor.html"


def test_job_history_renders_full_deferral_message_as_text():
    html = TEMPLATE.read_text()
    assert 'class="u-history-deferral"' in html
    assert "savedDevice.deferral_message || d.deferral_message" in html
    assert "escapeHtml(deferralMessage)" in html
    assert "title=\"${escapeHtml(deferralMessage)}\"" not in html


def test_queue_shows_persisted_cutoff_time():
    node = shutil.which("node")
    if not node:
        pytest.skip("Node.js is needed to execute the queue status renderer")
    html = TEMPLATE.read_text()
    sources = [
        re.search(rf"        function {name}\(.*?\n        \}}", html, re.S).group()
        for name in ("formatWhen", "renderQueueStatus")
    ]
    script = r'''
const assert = require('node:assert/strict'), vm = require('node:vm');
const source = JSON.parse(require('node:fs').readFileSync(0, 'utf8'));
const elements = Object.fromEntries(['Remaining', 'Current', 'Cutoff', 'NextWindow', 'Reason']
    .map(name => ['barQueue' + name, {textContent: ''}]));
const context = {document: {getElementById: id => elements[id]}};
vm.createContext(context);
vm.runInContext(source, context);
context.renderQueueStatus({cutoff_utc: '2020-06-23T08:30:00+00:00', ramp_ordinal: 1});
assert.equal(elements.barQueueCutoff.textContent, 'Cutoff: Tue, Jun 23 at 3:30 AM · Ramp window: 1');
context.renderQueueStatus(null);
assert.equal(elements.barQueueCutoff.textContent, '');
'''
    result = subprocess.run(
        [node, "-e", script], input=json.dumps("\n".join(sources)), capture_output=True,
        text=True, timeout=10, env=os.environ | {"TZ": "America/Chicago", "LC_ALL": "en_US.UTF-8"},
    )
    assert result.returncode == 0, result.stderr


@pytest.mark.parametrize(
    "device, expected_badge, expected_remaining",
    [
        ({"ip": "10.0.0.1", "status": "unknown"}, "1 unknown", "0 devices to update"),
        ({"ip": "10.0.0.1", "status": "behind"}, "Scheduled", "1 device to update"),
    ],
)
def test_unknown_firmware_is_not_update_work(device, expected_badge, expected_remaining):
    node = shutil.which("node")
    if not node:
        pytest.skip("Node.js is needed to execute the fleet status renderer")
    html = TEMPLATE.read_text()
    sources = [
        re.search(rf"        (?:async )?function {name}\(.*?\n        \}}", html, re.S).group()
        for name in ("updateSchedulerUI", "loadFleetStatus", "renderQueueStatus")
    ]
    tone_helper = re.search(r"        function setStatusTone\(.*?\n        \}", html, re.S).group()
    script = r'''
const assert = require('node:assert/strict'), vm = require('node:vm');
const [source, tone, device, expectedBadge, expectedRemaining] = JSON.parse(require('node:fs').readFileSync(0, 'utf8'));
const elements = Object.fromEntries(['barAutoToggle', 'barStateBadge', 'barNotice',
    'barRolloutSection', 'barQueueRemaining', 'barQueueCurrent', 'barQueueCutoff',
    'barQueueNextWindow', 'barQueueReason'].map(id => [id, {textContent: '', innerHTML: '', style: {},
        className: '', classList: {add(name) {this.value = name}, remove() {},
            contains() {return false}}, hidden: false}]));
const context = {
    document: {getElementById: id => elements[id] || null},
    fetch: async () => ({json: async () => ({devices: [device], summary: {total: 1}})}),
    fleetStatusMap: new Map(), lastSchedulerStatus: {state: 'idle'}, lastFleetTotal: 1,
    lastBehindCount: 0, lastUnknownCount: 0, lastAutoState: 'disabled', autoUpdateEnabled: false,
    topology: null, setToggleActive() {}, setHidden(element, hidden) {if (element) element.hidden = hidden;},
    syncDrawerPadding() {}, refreshFirmwareStop() {},
    updateTabBadges() {}, setStatusTone() {}
};
vm.createContext(context);
vm.runInContext(tone + '\n' + source.join('\n'), context);
(async () => {
    await context.loadFleetStatus();
    assert.equal(context.lastBehindCount, device.status === 'behind' ? 1 : 0);
    assert.equal(context.lastUnknownCount, device.status === 'unknown' ? 1 : 0);
    assert.ok(elements.barStateBadge.innerHTML.includes(expectedBadge));
    assert.ok(!elements.barStateBadge.innerHTML.includes('Up to date'));
    assert.equal(elements.barQueueRemaining.textContent, expectedRemaining);
})().catch(error => {console.error(error); process.exitCode = 1;});
'''
    result = subprocess.run(
        [node, "-e", script], input=json.dumps([sources, tone_helper, device, expected_badge, expected_remaining]),
        capture_output=True, text=True, timeout=10,
    )
    assert result.returncode == 0, result.stderr


@pytest.mark.parametrize("state", ["disabled", "blocked_safety"])
def test_schedule_stop_reason_is_visible_and_clears(state):
    node = shutil.which("node")
    if not node:
        pytest.skip("Node.js is needed to execute the schedule status renderer")
    html = TEMPLATE.read_text()
    source = re.search(r"        function updateSchedulerUI\(status\) \{\n.*?\n        \}", html, re.S)
    assert source
    tone_helper = re.search(r"        function setStatusTone\(.*?\n        \}", html, re.S)
    assert tone_helper
    assert 'aria-describedby="barNotice"' in html
    script = r'''
const assert = require('node:assert/strict'), vm = require('node:vm');
const [source, state, reason] = JSON.parse(require('node:fs').readFileSync(0, 'utf8'));
const elements = Object.fromEntries(['barAutoToggle', 'barStateBadge', 'barNotice',
    'barRolloutSection', 'drawerWeatherToggle', 'drawerWeatherStatus',
    'drawerWeatherTemp', 'headerTemp'].map(id => [id, {
        textContent: '', title: '', innerHTML: '', style: {},
        classList: {add(){}, remove(){}, toggle(){}, contains() {return true;}}, hidden: false
    }]));
const context = {
    document: {getElementById: id => elements[id] || null},
    autoUpdateEnabled: false, topology: null, lastFleetTotal: 1, lastBehindCount: 0, lastUnknownCount: 0,
    lastAutoState: 'disabled', setToggleActive() {},
    setHidden(element, hidden) {if (element) element.hidden = hidden;},
    syncDrawerPadding() {}, renderQueueStatus() {}, refreshFirmwareStop() {},
    displayTemp: value => value, tempUnit: 'c',
};
vm.createContext(context);
vm.runInContext(source, context);
context.updateSchedulerUI({state, block_reason: reason});
assert.equal(elements.barNotice.textContent.includes(reason), state !== 'disabled');
assert.equal(elements.barNotice.hidden, state === 'disabled');
assert.ok(elements.barStateBadge.innerHTML.includes(state === 'disabled' ? 'Off' : 'Paused'));
context.updateSchedulerUI({state: 'idle'});
assert.equal(elements.barNotice.textContent.includes(reason), false);
assert.equal(elements.barNotice.title.includes(reason), false);

const weatherNotice = 'Weather or location data unavailable. Weather Guard did not run.';
context.updateSchedulerUI({state, block_reason: reason, weather_status: weatherNotice});
assert.equal(elements.barNotice.textContent.includes(weatherNotice), state !== 'disabled');
assert.equal(elements.barNotice.textContent.includes(reason), state !== 'disabled');
assert.equal(elements.drawerWeatherStatus.textContent, weatherNotice);

context.updateSchedulerUI({state, weather: {temperature_c: 0, fetched_at: '2026-11-19T12:00:00'}});
assert.match(elements.drawerWeatherTemp.textContent, /^\(sampled .+: 0°C\)$/);
context.updateSchedulerUI({state, weather: {temperature_c: 0}});
assert.equal(elements.drawerWeatherTemp.textContent, '');
assert.equal(elements.drawerWeatherStatus.textContent, '');
assert.equal(elements.headerTemp.textContent, ' · 0°C');
assert.equal(elements.barNotice.textContent.includes(weatherNotice), false);
'''
    result = subprocess.run(
        [node, "-e", script], input=json.dumps([tone_helper.group() + "\n" + source.group(), state, "Resolve the failed device before a later window"]),
        capture_output=True, text=True, timeout=10,
    )
    assert result.returncode == 0, result.stderr
