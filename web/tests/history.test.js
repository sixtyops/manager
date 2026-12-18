import { test } from 'node:test';
import assert from 'node:assert/strict';
import { shortTime } from '../src/lib/api.js';
import { elapsed, historyRow, outcomes, targetGroups } from '../src/lib/history.js';

const start = '2026-12-16T11:25:00Z';
const end = '2026-12-16T11:32:12Z';
const rollout = {
  status: 'complete',
  scheduled: true,
  first_attempt_at: start,
  updated_at: end,
  family: 'tna-30x',
  target_version: '1.15.2',
};

test('limit completion to the scheduled window and time actual attempts', () => {
  const row = historyRow(rollout);
  assert.equal(row.label, 'Window complete');
  assert.equal(row.duration, '7 min');
  assert.equal(row.family, 'tna-30x');
  assert.equal(row.target, '1.15.2');
  assert.equal(elapsed(null, end), '');
  assert.equal(elapsed(end, start), '');
  assert.equal(elapsed(start, Date.parse(start) + 3100), '3 sec');
});

test('distinguish cutoff, recovery in progress and cancellation', () => {
  const queued = { ...rollout, status: 'queued', cutoff_utc_ms: 123 };
  assert.equal(historyRow(queued, 123).label, 'Window closed');
  assert.equal(historyRow({ ...queued, status: 'running' }, 123).label, 'running');
  assert.equal(
    historyRow({ ...queued, status: 'cancelled', held_reason: 'cutoff' }, 124).label,
    'cancelled',
  );
  assert.equal(
    historyRow({ ...queued, status: 'held', held_reason: 'cutoff' }, 124).label,
    'Window closed',
  );
});

test('separate failed, held, active and untouched devices', () => {
  const members = ['succeeded', 'failed', 'pending', 'pending', 'in_flight'].map(
    (status, device_id) => ({ status, device_id }),
  );
  assert.equal(
    outcomes({ members, status: 'held', held_device_id: 2, held_reason: 'ineligible' }),
    '1 verified · 1 failed · 1 held · 1 not started · 1 in progress',
  );
});

test('group by vendor, family and target across models and put problems first', () => {
  const base = {
    vendor: 'tachyon',
    family: 'tna-30x',
    target_version: '1.15.2',
    model: 'TNA-301',
    status: 'succeeded',
  };
  const members = [
    base,
    { ...base, model: 'TNA-303X' },
    { ...base, family: 'tns-100' },
    { ...base, vendor: 'other' },
    { ...base, target_version: '1.15.3', status: 'pending' },
    { ...base, status: 'failed' },
  ].map((m, device_id) => ({ ...m, device_id }));
  const groups = targetGroups({ members, status: 'held', held_device_id: 4, held_reason: 'ineligible' });
  assert.equal(groups.length, 4);
  assert.deepEqual(
    groups[0].members.map((m) => m.device_id),
    [5, 0, 1],
  );
  assert.equal(groups[0].verified, 2);
  assert.equal(groups[0].failed, 1);
  assert.equal(groups[1].held, 1);
  assert.equal(groups[1].target, '1.15.3');
  assert.equal(members[0].device_id, 0);
});

test('short time shows month, day and time, and the year only when it differs', () => {
  const now = new Date();
  const same = new Date(now.getFullYear(), 11, 17, 12, 50);
  assert.match(shortTime(same.getTime()), /^Dec 17, 12:50\sPM$/);
  const old = new Date(now.getFullYear() - 1, 11, 17, 12, 50);
  assert.match(shortTime(old.getTime()), /^Dec 17, \d{4}, 12:50/);
  assert.equal(shortTime(null), 'Unknown');
});
