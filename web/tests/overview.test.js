import { weatherStatus, windowState, remaining } from '../src/lib/work.js';
import { coverage, project, percent } from '../src/lib/forecast.js';
import { test } from 'node:test';
import assert from 'node:assert/strict';
import {
  missingTarget,
  fleetHealth,
  inWindow,
  nextAction,
  hasActivity,
  firmwareSummary,
} from '../src/lib/overview.js';
import { clock, currentRoute, section, flatten, scheduleHour, time } from '../src/lib/api.js';

const cpe = { role: 'cpe', status: 'offline' };
const ap = { role: 'ap', status: 'online', cpes: [cpe] };
const fleet = fleetHealth([ap, cpe]);
const mixed = fleetHealth([{ ...ap, status: 'offline' }, cpe]);
const window = { enabled: true, start_utc_ms: 1000, cutoff_utc_ms: 2000, window_end_utc_ms: 3000 };
const update = { device_count: 3, target_version: '2.0' };
const plan = { window, groups: [update] };
const off = { window: { enabled: false }, groups: [] };
const next = (health, preview, at = 999) => nextAction(health, preview, [], false, at);

test('count attached and unlinked offline CPEs separately from infrastructure', () => {
  const devices = flatten({
    aps: [ap],
    unlinked_cpes: [cpe, { role: 'cpe', status: 'online' }],
    switches: [],
    routers: [],
  });
  const health = fleetHealth(devices);
  assert.equal(health.total, 4);
  assert.equal(health.offlineCpes, 2);
  assert.equal(health.offline, 0);
  assert.equal(section(currentRoute('#offline-cpes')), 'fleet');
  assert.equal(next(health, off), null);
  assert.equal(next(health, plan, 1500).action, 'Review updates');
});

test('infrastructure connectivity only takes priority during maintenance', () => {
  assert.equal(inWindow(null, 1500), false);
  assert.equal(inWindow(off, 1500), false);
  assert.equal(next(mixed, off), null);
  for (const at of [999, 3000]) assert.equal(next(mixed, plan, at).action, 'Review updates');
  for (const at of [1000, 2999]) assert.equal(next(mixed, plan, at).action, 'Resolve connectivity');
  assert.equal(mixed.outage, '1 AP');
  assert.equal(fleetHealth([{ role: 'router', status: 'offline' }]).outage, '1 router');
  assert.equal(fleetHealth(Array(2).fill({ role: 'switch', status: 'offline' })).outage, '2 switches');
});

test('Global Stop, running work, holds and grants take precedence over a connectivity prompt', () => {
  for (const stop of [null, true]) assert.equal(nextAction(mixed, plan, [], stop, 1200).to, 'progress');
  for (const status of ['running', 'held'])
    assert.equal(nextAction(mixed, plan, [{ status }], false, 1200).to, 'progress');
  assert.equal(next(mixed, { ...plan, rollout: { armed: true } }, 1200).action, 'View next window');
  assert.equal(next(fleet, { ...plan, rollout: { status: 'queued' } }).action, 'Review and arm');
  assert.equal(
    next(fleet, {
      ...plan,
      rollout: { status: 'queued' },
      window: { ...window, cutoff_utc_ms: 100000000 },
    }).action,
    'Review updates',
  );
});

test('guide first use and distinguish missing targets, blocked groups and no work', () => {
  assert.equal(next(fleetHealth([]), off).to, 'add');
  const held = { ...update, blocked_reason: 'Firmware Hold' };
  assert.equal(
    next(fleet, { window, groups: [{ ...held, target_version: null }] }).to,
    'missing-targets',
  );
  assert.equal(next(fleet, { window, groups: [held] }).title, 'Updates on hold');
  assert.equal(next(fleet, { window, groups: [] }).action, undefined);
  assert.equal(firmwareSummary([update, held]), '3 eligible radios · 3 blocked');
  assert.equal(firmwareSummary([]), 'No updates planned');
});

test('only show activity when there are updates, config fixes or failures', () => {
  assert.equal(hasActivity([]), false);
  assert.equal(hasActivity([[123, 0, 0, 0]]), false);
  for (const row of [
    [123, 1, 0, 0],
    [123, 0, 1, 0],
    [123, 0, 0, 1],
  ])
    assert.ok(hasActivity([row]));
});

test('project the whole fleet over more than three windows without counting blocked devices', () => {
  const data = {
    now_ms: 0,
    windows: Array.from({ length: 6 }, (_, i) => [i * 86400000, i * 86400000 + 600000]),
    seconds_per_update: 300,
  };
  const preview = {
    window: { start_utc_ms: 0 },
    groups: [
      { device_count: 7 },
      { device_count: 1, blocked_reason: 'Hold' },
      { device_count: 2, blocked_reason: 'No target' },
    ],
  };
  const fleet = { total: 20, on_target: 10, without_target: 2 };
  const forecast = project(data, preview, 'all');
  const points = coverage(fleet, forecast.nights);
  assert.deepEqual(
    points.map((p) => p.percent),
    [50, 60, 70, 80, 85],
  );
  assert.equal(points.at(-1).start, 3 * 86400000);
  assert.equal(coverage(fleet, []).length, 1);
  assert.equal(percent(99.95), '>99%');
  assert.equal(percent(0.1), '<1%');
  assert.equal(percent(100), '100%');
});

test('use AM and PM for midnight, noon, local window cutoffs and timestamps', () => {
  assert.equal(scheduleHour('0'), '12:00 AM');
  assert.equal(scheduleHour(12), '12:00 PM');
  assert.equal(scheduleHour('23'), '11:00 PM');
  const cutoff = Date.UTC(2026, 11, 16, 18, 30);
  assert.equal(clock(cutoff, 'America/Chicago'), '12:30 PM');
  assert.equal(clock(cutoff, 'UTC'), '6:30 PM');
  assert.match(time(cutoff), /[AP]M$/);
});

test('activity hides missing Weather Guard and reports service failures', async () => {
  const failure = (status) => () => Promise.reject({ status });
  assert.equal(await weatherStatus(failure(404)), null);
  assert.equal(await weatherStatus(failure(503)), 'unavailable');
  assert.equal(await weatherStatus(async () => ({ status: 'cold' })), 'cold');
});

test('activity respects the armed cutoff and uses server time', () => {
  assert.equal(windowState({ window, now_ms: 1500 }), 'open');
  assert.equal(
    windowState({ window, work: { ...window, cutoff_utc_ms: 1500 }, now_ms: 1500 }),
    'closed',
  );
  assert.equal(windowState({ window: off.window }), 'off');
  assert.equal(windowState({ window: null }), 'unknown');
});

test('update estimate counts simultaneous radios once and deducts elapsed time', () => {
  const radios = [{ elapsed_seconds: 120 }, { elapsed_seconds: 60 }];
  const counts = { queued: 2 };
  assert.equal(remaining({ radios, counts, seconds_per_update: 180 }), 8);
  assert.equal(remaining({ radios, counts }), 14);
  assert.equal(currentRoute('#progress/42'), 'progress');
});

test('only open a single family when it covers all devices missing targets', () => {
  const group = { vendor: 'tachyon', family: 'tna-30x', model: 'TNA-301', device_count: 1 };
  assert.equal(missingTarget([group, update], 1).to, 'versions/tachyon/tna-30x');
  assert.equal(missingTarget([group], 2).to, 'missing-targets');
  assert.equal(missingTarget([group, { ...group, family: 'tna-303l' }], 2).to, 'missing-targets');
  assert.equal(
    missingTarget([group, { ...group, model: 'TNA-303X' }], 2).action,
    'Set target for TNA-30X',
  );
});
