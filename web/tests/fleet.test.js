import { test } from 'node:test';
import assert from 'node:assert/strict';
import { deviceStatus, fleetRows, filterRows, firmwareState, peerDisplay, snoozeLabel } from '../src/lib/fleet.js';

test('compare firmware numerically and distinguish older targets from missing evidence', () => {
  const target = '1.10.0.42';
  assert.equal(firmwareState('1.9.9.100', target), 'Out of date');
  assert.equal(firmwareState('1.10.0 rev 42', target), 'On target');
  assert.equal(firmwareState('1.10.0.43', target), 'Above target');
  assert.equal(firmwareState('unknown', target), 'Unknown');
  assert.equal(firmwareState(null, target), 'Unknown');
  assert.equal(firmwareState(target, null), 'No target');
});

test('filter each radio once, keep the AP reference, and match targets by vendor and model', () => {
  const common = { vendor: 'Tachyon', model: 'TNA-301', firmware_version: '1.1.0.1', status: 'online' };
  const child = { ...common, id: 2, hostname: 'Hill-East', role: 'cpe', last_error: 'login_failed' };
  const ap = { ...common, id: 1, role: 'ap', cpes: [child], pending_fingerprint: 'pending' };
  const site = {
    name: 'Ridge',
    aps: [ap],
    routers: [{ ...common, id: 3, role: 'router', vendor: 'other' }],
    switches: [{ ...common, id: 5, role: 'switch', model: 'switch' }],
    unlinked_cpes: [{ ...common, id: 4, role: 'cpe', model: 'other', status: 'offline' }],
  };
  const rows = fleetRows(site, [
    { vendor: 'tachyon', family: 'tna-30x', models: ['TNA-301'], target: { version: '1.2.0.1' } },
  ]);
  const ids = (filter, term = '') => filterRows(rows, filter, term).map(({ d }) => d.id);
  assert.deepEqual(ids('All', 'ridge'), [3, 5, 1, 2, 4]);
  assert.deepEqual(ids('All', 'connected'), [3, 5]);
  assert.deepEqual(ids('All', 'disconnected'), [4]);
  assert.deepEqual(ids('All', 'untrusted'), [1]);
  assert.deepEqual(ids('Needs attention'), [1, 2, 4]);
  assert.deepEqual(ids('Needs attention', 'login failed'), [2]);
  assert.deepEqual(ids('Offline CPEs'), [4]);
  assert.deepEqual(ids('Needs trust'), [1]);
  assert.deepEqual(ids('Out of date'), [1, 2]);
  assert.deepEqual(ids('No target'), [3, 5, 4]);
  assert.deepEqual(filterRows(fleetRows(site, null), 'No target', ''), []);
  assert.equal(rows[3].parent, ap);
  assert.equal(rows[3].family.family, 'tna-30x');
  assert.deepEqual(ids('All', 'hill-east'), [2]);
  assert.equal(fleetRows(site, null)[0].state, 'Target unavailable');
});

test('filter by vendor, role, snooze state, and their combination', () => {
  const base = { status: 'online', firmware_version: '1.0.0.1' };
  const site = {
    name: 'Ridge',
    snooze_until: null,
    aps: [
      { ...base, id: 1, role: 'ap', vendor: 'Tachyon', cpes: [{ ...base, id: 2, role: 'cpe', vendor: 'tachyon' }] },
      { ...base, id: 3, role: 'ap', vendor: 'cambium', snooze_until: 99, cpes: [] },
    ],
    routers: [],
    switches: [],
    unlinked_cpes: [],
  };
  const rows = fleetRows(site, null);
  const ids = (filter, extra) => filterRows(rows, filter, '', extra).map(({ d }) => d.id);
  assert.deepEqual(ids('All', { vendor: 'tachyon' }), [1, 2]);
  assert.deepEqual(ids('All', { role: 'ap' }), [1, 3]);
  assert.deepEqual(ids('Snoozed'), [3]);
  assert.deepEqual(ids('All', { vendor: 'tachyon', role: 'cpe' }), [2]);
  assert.deepEqual(ids('Snoozed', { vendor: 'tachyon' }), []);
  const sitewide = fleetRows({ ...site, snooze_until: 5 }, null);
  assert.equal(filterRows(sitewide, 'Snoozed', '').length, 3);
});

test('pending trust takes priority over connectivity and errors', () => {
  const offline = { status: 'offline', last_error: 'connection_failed' };
  assert.equal(deviceStatus({ ...offline, pending_fingerprint: 'pending' }).icon, 'untrusted');
  assert.equal(deviceStatus(offline).icon, 'offline');
  assert.equal(deviceStatus({ status: 'online', snmp_location_mismatch: true }).icon, 'warning');
  assert.equal(deviceStatus({ status: 'online', last_error: 'login_failed' }).icon, 'warning');
  assert.equal(deviceStatus({ status: 'online' }).icon, 'connected');
  assert.equal(deviceStatus({ status: 'unknown' }).icon, 'unknown');
});

test('compare Wave and ePMP versions without dropping release channels or build numbers', () => {
  assert.equal(firmwareState('4.1.3', '4.1.3', 'ubiquiti'), 'On target');
  assert.equal(firmwareState('4.1.10', '4.1.9'), 'Above target');
  assert.equal(firmwareState('4.1.2', '4.1.3'), 'Out of date');
  assert.equal(firmwareState('5.13.0-RC28', '5.13.0-RC28', 'cambium'), 'On target');
  assert.equal(firmwareState('5.13 rc.28', '5.13.0-RC28', 'cambium'), 'On target');
  assert.equal(firmwareState('5.13.0-RC9', '5.13.0-RC28'), 'Out of date');
  assert.equal(firmwareState('5.13.0-beta9', '5.13.0-RC1'), 'Out of date');
  assert.equal(firmwareState('5.13.0', '5.13.0-RC28'), 'Above target');
  assert.equal(firmwareState('4.8.0STA', '4.8.0', 'cambium'), 'Unknown');
  assert.equal(firmwareState('4.8.0', '4.8.0.1'), 'Unknown');
  assert.equal(firmwareState('unknown', 'unknown'), 'Unknown');
});

test('compare release channel before build so a stable-to-RC move shows as a downgrade', () => {
  assert.equal(firmwareState('4.1.3.1', '4.1.3.2-RC1', 'ubiquiti'), 'Above target');
  assert.equal(firmwareState('4.1.3.2-RC1', '4.1.3.1', 'ubiquiti'), 'Out of date');
  assert.equal(firmwareState('4.1.3.1-RC1', '4.1.3.2-RC1', 'ubiquiti'), 'Out of date');
  assert.equal(firmwareState('4.1.3.2-beta1', '4.1.3.1-RC1', 'ubiquiti'), 'Out of date');
  assert.equal(firmwareState('1.12.3.4', '1.12.3.5', 'tachyon'), 'Out of date');
  const device = { vendor: 'Ubiquiti', model: 'Wave-Nano', firmware_version: '4.1.3.1' };
  const site = { routers: [], switches: [], aps: [], unlinked_cpes: [device] };
  const family = { vendor: 'ubiquiti', models: [device.model], target: { version: '4.1.3.2-RC1' } };
  const [row] = fleetRows(site, [family]);
  assert.equal(row.state, 'Above target');
  assert.equal(row.firmware, 'Ahead of target (running 4.1.3.1, target 4.1.3.2-RC1, downgrades off)');
});

test('explain target, downgrade approval and missing evidence in Fleet', () => {
  const device = { vendor: 'Ubiquiti', model: 'Wave-Nano', firmware_version: '4.1.3' };
  const site = { routers: [], switches: [], aps: [], unlinked_cpes: [device] };
  const family = { vendor: 'ubiquiti', models: [device.model] };
  const title = (target) => fleetRows(site, [{ ...family, target }])[0].firmware;
  assert.equal(title({ version: '4.1.3' }), 'Up to date (4.1.3)');
  assert.equal(title({ version: '4.1.4' }), 'Update pending: 4.1.3 → 4.1.4');
  assert.equal(
    title({ version: '4.1.2' }),
    'Ahead of target (running 4.1.3, target 4.1.2, downgrades off)',
  );
  assert.match(title({ version: '4.1.2', downgrade_confirmed: true }), /downgrade confirmed/);
  assert.match(title(null), /No firmware target set/);
  assert.match(fleetRows(site, [])[0].firmware, /No matching firmware family/);
  assert.match(fleetRows(site, null)[0].firmware, /Firmware target unavailable/);
  device.firmware_version = null;
  assert.equal(title({ version: '4.1.3' }), 'Running version unavailable · Target 4.1.3');
});

test('health titles explain stale data, warnings and SSH trust', () => {
  assert.equal(deviceStatus({}).title, 'No recent connection status');
  assert.equal(deviceStatus({ last_error: 'login_failed' }).title, 'Device error: login failed');
  assert.match(deviceStatus({ snmp_location_mismatch: true }).title, /SNMP location/);
  assert.equal(
    deviceStatus({ pending_fingerprint: 'pending', pin_transport: 'ssh' }).title,
    'SSH host key awaiting approval',
  );
});

test('snooze tooltip uses UTC epoch seconds and an optional reason', () => {
  const snooze_until = Date.UTC(2026, 11, 24) / 1000;
  assert.equal(snoozeLabel({}), '');
  assert.equal(snoozeLabel({ snooze_until }), 'Snoozed until Dec 24');
  assert.equal(
    snoozeLabel({ snooze_until, snooze_reason: 'Tower climb' }),
    'Snoozed until Dec 24 — Tower climb',
  );
});

test('peer hints are searchable and display helpers degrade per field', () => {
  const hint = { model: 'TNA-303X', firmware: '1.12.0.3', system_name: 'Oak-Roof' };
  const base = { vendor: 'unknown', model: 'unknown', firmware_version: null, role: 'cpe', status: 'online' };
  const ap = { id: 1, ip: '10.0.0.1', vendor: 'tachyon', model: 'TNA-301', role: 'ap', status: 'online' };
  const site = {
    name: 'Ridge',
    routers: [],
    switches: [],
    unlinked_cpes: [],
    aps: [{ ...ap, cpes: [{ ...base, id: 2, ip: '10.0.0.2', peer_hint: hint }] }],
  };
  const rows = fleetRows(site, []);
  for (const term of ['tna-303x', '1.12.0.3', 'oak-roof'])
    assert.deepEqual(filterRows(rows, 'All', term).map(({ d }) => d.id), [2]);

  const tip = 'Reported by AP 10.0.0.1. Unverified until Manager polls this radio directly.';
  assert.deepEqual(peerDisplay({ ...base, peer_hint: hint }, ap), {
    hinted: true, unverified: true, tip, name: 'Oak-Roof', model: 'TNA-303X', firmware: '1.12.0.3',
  });
  const partial = peerDisplay({ ...base, peer_hint: { model: 'TNA-303X' } }, undefined);
  assert.equal(partial.model, 'TNA-303X');
  assert.equal(partial.firmware, '—');
  assert.equal(partial.name, undefined);
  assert.match(partial.tip, /^Reported by parent AP\. /);
  const none = peerDisplay({ ...base, peer_hint: null }, ap);
  assert.deepEqual(none, {
    hinted: false, unverified: true, tip: undefined, name: undefined, model: '—', firmware: '—',
  });
  const verified = peerDisplay({ ...base, vendor: 'tachyon', model: 'TNA-301', firmware_version: '1.1.0.1', peer_hint: null }, ap);
  assert.equal(verified.unverified, false);
  assert.equal(verified.model, 'TNA-301');
  assert.equal(verified.firmware, '1.1.0.1');
});
