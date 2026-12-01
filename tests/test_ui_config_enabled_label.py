"""Check that enabling a policy changes its label without claiming device application."""

import json
import os
from pathlib import Path
import shutil
import subprocess

import pytest

TEMPLATE = Path(__file__).resolve().parents[1] / "updater/templates/monitor.html"


def test_enabling_policy_updates_labels_without_claiming_device_application():
    node = shutil.which("node")
    module = os.environ.get("SIXTYOPS_UI_PLAYWRIGHT_MODULE", "playwright")
    executable = os.environ.get("SIXTYOPS_UI_CHROMIUM_EXECUTABLE")
    if not node:
        pytest.skip("Node.js is required for this browser test")
    if not executable or not Path(executable).is_file():
        pytest.skip("A cached Chromium executable is required for this browser test")
    probe = subprocess.run(
        [node, "-e", "require(process.argv[1]).chromium" , module],
        text=True, capture_output=True, timeout=10,
    )
    if probe.returncode:
        pytest.skip("An existing Playwright package is required for this browser test")

    source = TEMPLATE.read_text(encoding="utf-8")
    start = source.index("        async function toggleConfigEnabled(toggleEl) {")
    end = source.index("\n        }", start) + len("\n        }")
    function = source[start:end]
    script = r'''
const assert=require('node:assert/strict');
const [modulePath, executablePath, fn]=JSON.parse(require('node:fs').readFileSync(0,'utf8'));
(async()=>{
 const browser=await require(modulePath).chromium.launch({executablePath});
 try {
  const page=await browser.newPage();
  await page.setContent('<span id="configTemplateBadge">0 enabled</span><span id="cfgStatus-snmp"></span><div id="cfgSection-snmp"></div><button id="toggle"></button>');
  await page.evaluate(async fn=>{
   window.configTemplates=[{id:7,category:'snmp',enabled:0}];
   window.setToggleActive=(el,on)=>el.classList.toggle('active',on);
   window.showToast=()=>{};
   window.fetch=async()=>({ok:true});
   window.toggleConfigEnabled=eval('('+fn.replace('async function toggleConfigEnabled','async function')+')');
   const toggle=document.querySelector('#toggle'); toggle.dataset.category='snmp';
   await window.toggleConfigEnabled(toggle);
  },fn);
  assert.equal(await page.locator('#configTemplateBadge').textContent(),'1 enabled');
  assert.equal(await page.locator('#cfgStatus-snmp').textContent(),'Enabled');
  assert.doesNotMatch(await page.locator('#cfgStatus-snmp').textContent(),/applied|received|enforced/i);
 } finally {await browser.close();}
})().catch(error=>{console.error(error);process.exitCode=1;});
'''
    result = subprocess.run(
        [node, "-e", script],
        input=json.dumps([module, executable, function]),
        text=True, capture_output=True, timeout=30,
    )
    assert result.returncode == 0, result.stderr
