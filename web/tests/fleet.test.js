import { test } from 'node:test';
import assert from 'node:assert/strict';
import { deviceStatus, fleetRows, filterRows, firmwareState } from '../src/lib/fleet.js';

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

test('pending trust takes priority over connectivity and errors', () => {
  const offline = { status: 'offline', last_error: 'connection_failed' };
  assert.equal(deviceStatus({ ...offline, pending_fingerprint: 'pending' }).icon, 'untrusted');
  assert.equal(deviceStatus(offline).icon, 'offline');
  assert.equal(deviceStatus({ status: 'online', snmp_location_mismatch: true }).icon, 'warning');
  assert.equal(deviceStatus({ status: 'online', last_error: 'login_failed' }).icon, 'warning');
  assert.equal(deviceStatus({ status: 'online' }).icon, 'connected');
  assert.equal(deviceStatus({ status: 'unknown' }).icon, 'unknown');
});
