import { test } from 'node:test';
import assert from 'node:assert/strict';
import { canRetryPoll, retryPollTip, retryPoll } from '../src/lib/fleet.js';

const now = Date.now();
const later = Math.floor(now / 1000) + 3600;
const failing = { id: 7, ip: '10.0.0.7', last_error: 'authentication_failed', next_poll_at: later };

test('show retry only for admins on backed-off error devices', () => {
  assert.equal(canRetryPoll(failing, true, now), true);
  assert.equal(canRetryPoll(failing, false, now), false);
  assert.equal(canRetryPoll({ ...failing, last_error: null }, true, now), false);
  assert.equal(canRetryPoll({ ...failing, pending_fingerprint: 'fp' }, true, now), false);
  assert.equal(
    canRetryPoll({ ...failing, next_poll_at: Math.floor(now / 1000) + 30 }, true, now),
    false,
  );
  assert.equal(canRetryPoll({ ...failing, next_poll_at: 0 }, true, now), false);
});

test('tooltip names the 24h login pause and other errors tersely', () => {
  assert.match(
    retryPollTip(failing),
    /^Retry poll now\. Paused 24h after failed login; next auto retry /,
  );
  assert.match(
    retryPollTip({ ...failing, last_error: 'connection_timeout' }),
    /^Retry poll now\. connection timeout error; next auto retry /,
  );
  assert.equal(retryPollTip(failing, true), 'Retrying…');
});

test('retry posts to the device endpoint, then refreshes', async () => {
  const calls = [];
  await retryPoll(
    async (...a) => calls.push(a),
    failing,
    async () => calls.push('refresh'),
  );
  assert.deepEqual(calls, [['devices/7/retry-poll', {}], 'refresh']);
});

test('retry surfaces the API error and skips refresh', async () => {
  let refreshed = false;
  const fail = async () => {
    throw Error('Retry too soon.');
  };
  await assert.rejects(
    retryPoll(fail, failing, async () => (refreshed = true)),
    /Retry too soon/,
  );
  assert.equal(refreshed, false);
});
