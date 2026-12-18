import { test } from 'node:test';
import assert from 'node:assert/strict';
import { readFileSync, readdirSync } from 'node:fs';
import { dismissOutside, outside } from '../src/lib/dismiss.js';

function fake({ busy = false, blocked } = {}) {
  const handlers = {};
  const dialog = {
    open: true,
    closed: 0,
    getBoundingClientRect: () => ({ left: 10, right: 110, top: 10, bottom: 110 }),
    addEventListener: (type, fn) => (handlers[type] = fn),
    removeEventListener: (type) => delete handlers[type],
    requestClose() {
      if (!busy) this.closed++;
    },
  };
  const press = (target, x, y, type) => handlers[type]({ target, clientX: x, clientY: y });
  const click = (target, x, y) => {
    press(target, x, y, 'pointerdown');
    press(target, x, y, 'pointerup');
  };
  dismissOutside(dialog, blocked);
  return { dialog, click, press };
}

test('outside() is true only beyond the card edges', () => {
  const r = { left: 10, right: 110, top: 10, bottom: 110 };
  assert.equal(outside(r, 5, 50), true);
  assert.equal(outside(r, 50, 120), true);
  assert.equal(outside(r, 50, 50), false);
  assert.equal(outside(r, 10, 110), false);
});

test('backdrop press closes the dialog', () => {
  const { dialog, click } = fake();
  click(dialog, 2, 2);
  assert.equal(dialog.closed, 1);
});

test('presses inside the card or on its content do not close', () => {
  const { dialog, click } = fake();
  click(dialog, 50, 50);
  click({}, 2, 2);
  assert.equal(dialog.closed, 0);
});

test('a drag that starts inside and ends on the backdrop does not close', () => {
  const { dialog, press } = fake();
  press(dialog, 50, 50, 'pointerdown');
  press(dialog, 2, 2, 'pointerup');
  assert.equal(dialog.closed, 0);
});

test('a busy dialog that blocks cancel stays open', () => {
  const { dialog, click } = fake({ busy: true });
  click(dialog, 2, 2);
  assert.equal(dialog.closed, 0);
});

test('every modal dialog in the console dismisses on outside click', () => {
  const dir = new URL('../src/lib/', import.meta.url);
  for (const file of readdirSync(dir).filter((f) => f.endsWith('.svelte'))) {
    const source = readFileSync(new URL(file, dir), 'utf8');
    for (const tag of source.match(/<dialog\b[^>]*>/g) ?? []) {
      assert.match(tag, /use:dismissOutside/, `${file} dialog lacks use:dismissOutside`);
    }
  }
});

test('Fleet shows the snooze icon at site and device rows, visible on hover, focus, touch and active snooze', () => {
  const source = readFileSync(new URL('../src/lib/Fleet.svelte', import.meta.url), 'utf8');
  assert.match(source, /scope="sites"[^>]*\bicon\b/);
  assert.match(source, /scope="devices"[^>]*\bicon\b/);
  assert.match(source, /\.radio:hover \.row-snooze/);
  assert.match(source, /focus-within/);
  assert.match(source, /@media \(hover: none\)/);
});

test('a blocked press (unsaved input) keeps the dialog open', () => {
  let dirty = true;
  const { dialog, click } = fake({ blocked: () => dirty });
  click(dialog, 2, 2);
  assert.equal(dialog.closed, 0);
  dirty = false;
  click(dialog, 2, 2);
  assert.equal(dialog.closed, 1);
});

test('Inventory blocks backdrop dismiss while typed input is unsaved; Fleet hints at SNMP sysLocation', () => {
  const inv = readFileSync(new URL('../src/lib/Inventory.svelte', import.meta.url), 'utf8');
  assert.match(inv, /use:dismissOutside=\{\(\) => unsaved\}/);
  const fleet = readFileSync(new URL('../src/lib/Fleet.svelte', import.meta.url), 'utf8');
  assert.match(fleet, /Set SNMP sysLocation on a radio/);
});
