import { test } from 'node:test';
import assert from 'node:assert/strict';
import { readFileSync } from 'node:fs';

test('Retry is a non-submit button, so a failed preview reload never submits the settings form', () => {
  const source = readFileSync(new URL('../src/lib/Load.svelte', import.meta.url), 'utf8');
  const retry = /<button\b[^>]*>\s*Retry\s*<\/button>/.exec(source);
  assert.ok(retry, 'Load.svelte renders a Retry button');
  assert.match(retry[0], /\btype="button"/);
});
