import { test } from 'node:test';
import assert from 'node:assert/strict';
import { project, series } from '../src/lib/forecast.js';
import { currentRoute, flatten, section, display } from '../src/lib/api.js';

test('projection excludes blocked radios and starts before the cutoff only', () => {
  const data = {
    now_ms: 300000,
    windows: [
      [0, 600000],
      [86400000, 88200000],
    ],
    seconds_per_update: 300,
  };
  const plan = {
    window: { start_utc_ms: 0 },
    groups: [{ device_count: 3 }, { device_count: 10, blocked_reason: 'Hold' }],
  };
  assert.deepEqual(project(data, plan), {
    eligible: 3,
    nights: [
      { start: 0, count: 1 },
      { start: 86400000, count: 2 },
    ],
    finish: 87000000,
  });
  assert.equal(project({ ...data, windows: [[0, 300000]] }, plan).finish, null);
});
test('the activity comparison uses UTC calendar years and only counts the chosen metric', () => {
  const data = {
    now_ms: Date.UTC(2024, 1, 29, 13),
    hourly: [
      [Date.UTC(2023, 1, 28, 13) / 1000, 2, 3, 4],
      [Date.UTC(2024, 1, 29, 12) / 1000, 5, 6, 7],
    ],
  };
  assert.equal(series(data, 1, 1, true).total, 2);
  assert.equal(series(data, 1, 2).total, 6);
  assert.equal(series(data, 1, 3).values[22], 7);
});
test('site search includes all topology branches', () => {
  const site = {
    aps: [{ id: 1, cpes: [{ id: 2 }] }],
    unlinked_cpes: [{ id: 3 }],
    routers: [{ id: 4 }],
    switches: [{ id: 5 }],
  };
  assert.deepEqual(
    flatten(site).map((d) => d.id),
    [1, 2, 4, 5, 3],
  );
});
test('use only known screens and hide secret references', () => {
  assert.equal(currentRoute('#constructor'), 'overview');
  assert.equal(currentRoute('#rules'), 'timing');
  assert.equal(currentRoute('#versions/cambium/epmp-ac'), 'versions');
  assert.equal(currentRoute('#versions/cambium/'), 'overview');
  assert.equal(display({ secret: { version: 1 } }), 'Hidden');
});
