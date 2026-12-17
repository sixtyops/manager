import assert from 'node:assert/strict';
import test from 'node:test';

import {
  defaultComparePair,
  downloadUrl,
  fleetExportUrl,
  redactConfig,
  redactDiffLines,
  shortHash,
} from '../src/lib/snapshots.js';

test('defaultComparePair selects previous and latest backups when at least two exist', () => {
  assert.deepEqual(defaultComparePair([]), { a: '', b: '' });
  assert.deepEqual(defaultComparePair([{ id: 7 }]), { a: '', b: '' });
  assert.deepEqual(defaultComparePair([{ id: 12 }, { id: 9 }, { id: 4 }]), {
    a: '9',
    b: '12',
  });
});

test('downloadUrl encodes IP and optional snapshot id', () => {
  assert.equal(downloadUrl('192.0.2.1'), '/api/configs/192.0.2.1/download');
  assert.equal(downloadUrl('192.0.2.1', 42), '/api/configs/192.0.2.1/download?snapshot_id=42');
  assert.equal(downloadUrl('2001:db8::1'), '/api/configs/2001%3Adb8%3A%3A1/download');
  assert.equal(fleetExportUrl(), '/api/configs/export');
});

test('shortHash returns first 8 characters safely', () => {
  assert.equal(shortHash('0123456789abcdef'), '01234567');
  assert.equal(shortHash(null), '');
});

test('redactConfig and redactDiffLines mask secrets and SNMP communities', () => {
  const scrubbed = redactConfig({
    system: { hostname: 'ap-1', password: 'secret-value' },
    snmp: { community: 'public-ro' },
  });
  assert.equal(scrubbed.system.hostname, 'ap-1');
  assert.equal(scrubbed.system.password, 'Redacted');
  assert.equal(scrubbed.snmp.community, 'Redacted');

  const lines = redactDiffLines(['+ /snmp/community: "secret-comm"', '- /system/hostname: "ap-1"']);
  assert.equal(lines[0], '+ /snmp/community: Redacted');
  assert.equal(lines[1], '- /system/hostname: "ap-1"');
});
