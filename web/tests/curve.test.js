import { test } from 'node:test';
import assert from 'node:assert/strict';
import { project } from '../src/lib/forecast.js';
import { startLabel } from '../src/lib/work.js';

const data = {
  now_ms: 0,
  seconds_per_update: 60,
  windows: Array.from({ length: 8 }, (_, i) => [86400000 * i, 86400000 * i + 7200000]),
};
const plan = { window: { start_utc_ms: 0 }, groups: [{ device_count: 100 }] };
test('nightly presets preserve the end reserve and a late start', () => {
  const bars = (preset, source = data) => project(source, plan, preset).nights.map((n) => n.count);
  assert.deepEqual(bars('exponential'), [1, 2, 5, 15, 50, 27]);
  assert.deepEqual(bars('linear'), Array(8).fill(5));
  assert.deepEqual(bars('all'), [100]);
  assert.deepEqual(bars('all', { ...data, now_ms: 7140000 }), [1, 99]);
  assert.equal(project({ ...data, now_ms: 7200000 }, plan, 'all').nights[0].start, 86400000);
});
test('the forecast stops at the first release over budget', () => {
  const mixed = {
    ...plan,
    groups: [{ device_count: 5 }],
    curve: { order: [0, 1, 1, 0, 0], stages: [5, 0], preset: 'exponential' },
  };
  assert.deepEqual(
    project(data, mixed).nights.map((n) => n.count),
    [2, 3],
  );
});
test('start copy follows the scheduled calendar across midnight and spring DST', () => {
  const start = Date.parse('2027-03-14T08:00:00Z');
  const win = { start_utc_ms: start, cutoff_utc_ms: start + 60000, timezone: 'America/Chicago' };
  assert.equal(startLabel(win, start), 'starts now');
  assert.equal(startLabel(win, start + 60000), 'window closed');
  assert.equal(startLabel(win, start - 1000), 'starts today 3:00 AM');
  assert.equal(startLabel(win, start - 3 * 3600000), 'starts tomorrow 3:00 AM');
  assert.equal(startLabel(win, start - 48 * 3600000), 'starts Mar 14 3:00 AM');
});
