import { test } from 'node:test';
import assert from 'node:assert/strict';
import { choices, metadata, grantFor, verifying } from '../src/lib/releases.js';
import { radioUrl } from '../src/lib/api.js';
import { redactConfig, redactDiffLines } from '../src/lib/snapshots.js';

const stable = { version: '1.15.1.55177', channel: 'stable', sha256: 'ab', downloaded: true };
const family = {
  vendor: 'tachyon',
  family: 'tna-30x',
  models: ['TNA-301'],
  releases: [stable],
  latest_stable: stable,
};

test('a beta radio can downgrade to the current latest stable once', () => {
  const older = { ...stable, requires_downgrade: true };
  const catalog = { ...family, releases: [older, older], target: stable };
  assert.deepEqual(choices(catalog), [{ ...older, stable: true }]);
  catalog.target = { ...stable, pinned: true };
  assert.equal(choices(catalog).length, 1);
  catalog.target.downgrade_confirmed = true;
  assert.deepEqual(choices(catalog), []);
  catalog.target.sha256 = 'different';
  assert.equal(choices(catalog).length, 1);
});

test('a pinned latest stable offers follow and marks the pin current', () => {
  assert.deepEqual(choices({ ...family, target: { ...stable, pinned: true } }), [
    { ...stable, follow: true, current: false },
    { ...stable, current: true },
  ]);
});

test('an unpinned family lists follow first and marks it current', () => {
  const [first, ...rest] = choices({ ...family, target: stable });
  assert.deepEqual(first, { ...stable, follow: true, current: true });
  assert.deepEqual(rest, [{ ...stable, current: false }]);
});

test('a discovered release can be pinned and shows its download state', () => {
  const beta = { version: '1.15.2.55273', channel: 'beta', sha256: '', downloaded: false };
  const catalog = { ...family, releases: [beta, stable], target: stable };
  const discovered = choices(catalog).find((o) => o.version === beta.version);
  assert.equal(discovered.current, false);
  assert.equal(discovered.pending, undefined);
  assert.equal(verifying({ families: [catalog] }), false);
  for (const state of ['downloading', 'verify_failed']) {
    catalog.target = { version: beta.version, sha256: null, pinned: true, verification_state: state };
    const [follow, ...pinned] = choices(catalog);
    assert.equal(follow.follow, true);
    assert.equal(follow.current, false);
    assert.deepEqual(pinned[0], { ...beta, current: false, pending: state });
    assert.equal(verifying({ families: [catalog] }), state === 'downloading');
  }
});

test('derive approval facts only for matching radios and original filenames', () => {
  const radio = { id: 1, vendor: 'Tachyon', model: 'TNA-301', firmware_version: '1.16.1 rev 234' };
  const devices = [
    radio,
    { ...radio, model: 'TNA-303L' },
    { ...radio, firmware_version: null },
    { ...radio, vendor: 'other' },
    { ...radio, firmware_version: stable.version },
  ];
  assert.equal(metadata('unknown.bin', [family], devices), null);
  assert.equal(metadata('tna-303l-v1.15.1-r55177.bin', [family], devices), null);
  const parsed = metadata('tna-30x-v1.15.1-r55177-sysupgrade.bin', [family], devices);
  assert.deepEqual(parsed.groups, [
    {
      vendor: 'tachyon',
      model: 'TNA-301',
      target_version: stable.version,
      running_version: '1.16.1.234',
      allow_downgrade: true,
      devices: [radio],
    },
  ]);
});

test('grants match the plan, window and dispatch binding', () => {
  const plan = { id: 1, window_key: 'one', plan_digest: 'ab' };
  const grant = { ...plan, job_kind: 'firmware_rollout', job_id: 1 };
  assert.equal(grantFor([grant], plan), grant);
  for (const changed of [{ id: 2 }, { window_key: 'two' }, { plan_digest: 'cd' }, { status: 'queued' }])
    assert.equal(grantFor([grant], { ...plan, ...changed }), undefined);
  assert.equal(grantFor([grant], plan, 'config_job'), undefined);
  assert.equal(
    grantFor([{ ...grant, job_kind: 'config_job' }], { ...plan, job_id: 1 }, 'config_job').job_id,
    1,
  );
});

test('radio links require an IP literal and explicit HTTP selection', () => {
  assert.equal(radioUrl('192.0.2.1'), 'https://192.0.2.1/');
  assert.equal(radioUrl('2001:db8::2', true), 'http://[2001:db8::2]/');
  for (const value of ['example.org', '1234', '0127.0.0.1', '192.0.2.1@host', '999.0.0.1'])
    assert.equal(radioUrl(value, true), null);
});

test('snapshot and diff displays hide nested credentials', () => {
  assert.deepEqual(redactConfig([{ password: 'fixture' }]), [{ password: 'Redacted' }]);
  assert.equal(redactDiffLines(['+ "community": "fixture"']).join('').includes('fixture'), false);
});
