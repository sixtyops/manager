import { test } from 'node:test';
import assert from 'node:assert/strict';
import { engineLimit, reasonText, savedLimit, validLimit } from '../src/lib/concurrency.js';

test('the limit accepts whole numbers from 1 to 16 only', () => {
  for (const ok of [1, 4, 16]) assert.equal(validLimit(ok), true);
  for (const bad of [0, 17, -1, 2.5, null, undefined, NaN, '4']) assert.equal(validLimit(bad), false);
});

test('the saved limit needs the decimal string the settings API offers', () => {
  assert.equal(savedLimit({ firmware_linear_concurrency: '4' }), 4);
  assert.equal(savedLimit({ firmware_linear_concurrency: '16' }), 16);
  for (const bad of ['0', '17', '', '2.5', '1e1', 4, null])
    assert.equal(savedLimit({ firmware_linear_concurrency: bad }), undefined);
  assert.equal(savedLimit({}), undefined);
});

test('the shared fixture reports one at a time for the canary', () => {
  const plan = { concurrency: { requested: 4, effective: 1, reason: 'canary' } };
  assert.deepEqual(engineLimit(plan), plan.concurrency);
  assert.match(reasonText('canary'), /one radio at a time/);
});

test('a missing or malformed engine report falls back to serial copy', () => {
  assert.equal(engineLimit(null), null);
  assert.equal(engineLimit({}), null);
  assert.equal(engineLimit({ concurrency: { requested: '4', effective: 1, reason: 'canary' } }), null);
  assert.equal(engineLimit({ concurrency: { requested: 4, effective: 1 } }), null);
  assert.equal(reasonText(''), '');
});
