"""Check next-window labels with the monitor template in cached Chromium."""

import json
import os
from pathlib import Path
import shutil
import subprocess

import pytest


ROOT = Path(__file__).resolve().parents[1]
TEMPLATE = ROOT / "updater/templates/monitor.html"


def test_next_window_estimate_labels_and_blocker_state():
    node = shutil.which("node")
    module = os.environ.get("SIXTYOPS_UI_PLAYWRIGHT_MODULE", "playwright")
    executable = os.environ.get("SIXTYOPS_UI_CHROMIUM_EXECUTABLE")
    module_available = node and subprocess.run(
        [node, "-e", "require.resolve(process.argv[1])", module],
        capture_output=True,
        check=False,
    ).returncode == 0
    if not node or not module_available or not executable or not Path(executable).is_file():
        pytest.skip("An existing Node, Playwright package, and cached Chromium are required")

    source = TEMPLATE.read_text(encoding="utf-8")
    start = source.index("        function formatWhen(iso)")
    end = source.index("\n        function compareVersions", start)
    functions = source[start:end]
    script = r'''
const assert = require('node:assert/strict');
const [modulePath, executablePath, functions] = JSON.parse(require('node:fs').readFileSync(0, 'utf8'));
(async () => {
 const browser = await require(modulePath).chromium.launch({executablePath});
 try {
  const page = await browser.newPage();
  await page.setContent('<main id="result"></main>');
  const cases = [
   {name:'estimate', info:{next_attempt_iso:'2026-12-08T03:00:00'}, expected:['Next window estimate:', 'Admission status unavailable']},
   {name:'blocked estimate', info:{next_attempt_iso:'2026-12-08T03:00:00',next_attempt_reason:'Waiting for the firmware hold to clear'}, expected:['Next window estimate:', 'Blocked: Waiting for the firmware hold to clear']},
   {name:'schedule off', info:{next_attempt_iso:null,next_attempt_reason:'Auto-update is off'}, expected:['Next window: unavailable', 'Auto-update is off']},
   {name:'invalid timezone', info:{next_attempt_iso:null,next_attempt_reason:'Invalid timezone'}, expected:['Next window: unavailable', 'Invalid timezone']},
   {name:'no window', info:{next_attempt_iso:null,next_attempt_reason:'No maintenance window is set'}, expected:['Next window: unavailable', 'No maintenance window is set']},
   {name:'missing next window', info:{next_attempt_iso:null,next_attempt_reason:null}, expected:['Next window: unavailable']},
   {name:'missing blocker result', info:{next_attempt_iso:'2026-12-08T03:00:00',next_attempt_reason:null}, expected:['Next window estimate:', 'Admission status unavailable']},
  ];
  for (const test of cases) {
   const output = await page.evaluate(({functions, info}) => {
    const fleetStatusMap = new Map([['192.0.2.1', info]]);
    return new Function('fleetStatusMap', `${functions}; return nextAttemptPresentation('192.0.2.1');`)(fleetStatusMap);
   }, {functions, info:test.info});
   const text = [output.estimate, output.state].filter(Boolean).join(' · ');
   for (const expected of test.expected) assert.ok(text.includes(expected), `${test.name}: ${text}`);
   assert.ok(text, `${test.name}: expected visible text`);
   await page.locator('#result').evaluate((element, value) => { element.textContent = value; }, text);
   assert.equal(await page.locator('#result').textContent(), text);
  }
 } finally { await browser.close(); }
})().catch(error => { console.error(error); process.exitCode = 1; });
'''
    result = subprocess.run(
        [node, "-e", script],
        input=json.dumps([module, executable, functions]),
        text=True,
        capture_output=True,
        timeout=30,
    )
    assert result.returncode == 0, result.stderr
