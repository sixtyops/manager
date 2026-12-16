import { test } from 'node:test';
import assert from 'node:assert/strict';
import { scheduleZones } from '../src/lib/timezones.js';

const browser = {
  DateTimeFormat: () => ({ resolvedOptions: () => ({ timeZone: 'America/Chicago' }) }),
  supportedValuesOf: () => ['America/Chicago', 'Europe/Paris'],
};

test('a new or automatic schedule uses the browser zone without duplicate options', () => {
  for (const saved of [undefined, '', 'auto']) {
    const zones = scheduleZones(saved, browser);
    assert.equal(zones.selected, 'America/Chicago');
    assert.deepEqual(zones.choices, ['America/Chicago', 'UTC', 'Europe/Paris']);
  }
});

test('retain an explicit fleet time zone even if the browser lists a different alias', () => {
  for (const saved of ['US/Eastern', 'UTC', 'Europe/Paris']) {
    const zones = scheduleZones(saved, browser);
    assert.equal(zones.selected, saved);
    assert.ok(zones.choices.includes(saved));
  }
});

test('missing detection leaves a choice instead of assuming UTC', () => {
  const zones = scheduleZones('auto', {
    ...browser,
    DateTimeFormat: () => {
      throw new Error();
    },
  });
  assert.equal(zones.selected, '');
  assert.deepEqual(zones.choices, ['UTC', 'America/Chicago', 'Europe/Paris']);
  assert.equal(scheduleZones('Europe/Paris', {}).selected, 'Europe/Paris');
});
