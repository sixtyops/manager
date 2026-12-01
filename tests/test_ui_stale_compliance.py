"""Check unknown config compliance in the real monitor template functions."""

import json
import os
from pathlib import Path
import shutil
import subprocess

import pytest

TEMPLATE = Path(__file__).resolve().parents[1] / "updater/templates/monitor.html"


def test_unknown_config_is_labeled_and_excluded_from_badge():
    node = shutil.which("node")
    module = os.environ.get("SIXTYOPS_UI_PLAYWRIGHT_MODULE", "playwright")
    executable = os.environ.get("SIXTYOPS_UI_CHROMIUM_EXECUTABLE")
    if not node:
        pytest.skip("Node.js is required for this browser test")
    if not executable or not Path(executable).is_file():
        pytest.skip("A cached Chromium executable is required for this browser test")
    probe = subprocess.run(
        [node, "-e", "require(process.argv[1]).chromium", module],
        text=True, capture_output=True, timeout=10,
    )
    if probe.returncode:
        pytest.skip("An existing Playwright package is required for this browser test")

    source = TEMPLATE.read_text(encoding="utf-8")
    cell_start = source.index("        function configStatusCell(ip) {")
    cell_end = source.index("\n        function configLastCheckedCell", cell_start)
    badge_start = source.index("        function updateTabBadges() {")
    badge_end = source.index("\n        }", badge_start) + len("\n        }")
    functions = source[cell_start:cell_end] + "\n" + source[badge_start:badge_end]
    script = r'''
const assert=require('node:assert/strict');
const [modulePath, executablePath, functions]=JSON.parse(require('node:fs').readFileSync(0,'utf8'));
(async()=>{
 const browser=await require(modulePath).chromium.launch({executablePath});
 try {
  const page=await browser.newPage();
  await page.setContent('<span id="modeTabFwBadge"></span><span id="modeTabCfgBadge"></span>');
  await page.evaluate(source=>{
   window.configLoaded=true;
   window.configLoadFailed=false;
   window.configCompliance={'10.0.0.1':{compliant:null,stale:true},'10.0.0.2':{compliant:false}};
   window.topology={sites:[{aps:[{ip:'10.0.0.1',cpes:[{ip:'10.0.0.2'}]}]}]};
   window.walkSiteAPs=function*(site){yield* site.aps;};
   window.computeFleetStatusCounts=()=>({behind:0});
   window.escapeHtml=value=>String(value).replaceAll('&','&amp;').replaceAll('"','&quot;');
   window.updateTabBadges=new Function(`${source}; return updateTabBadges;`)();
   window.configStatusCell=new Function(`${source}; return configStatusCell;`)();
   document.querySelector('#modeTabCfgBadge').style.display='none';
  },functions);
  assert.match(await page.evaluate(()=>window.configStatusCell('10.0.0.1')),/Unknown/);
  await page.evaluate(()=>window.updateTabBadges());
  assert.equal(await page.locator('#modeTabCfgBadge').textContent(),'1');
 } finally {await browser.close();}
})().catch(error=>{console.error(error);process.exitCode=1;});
'''
    result = subprocess.run(
        [node, "-e", script],
        input=json.dumps([module, executable, functions]),
        text=True, capture_output=True, timeout=30,
    )
    assert result.returncode == 0, result.stderr


def test_compliance_refresh_keeps_last_successful_check_after_failure():
    node = shutil.which("node")
    module = os.environ.get("SIXTYOPS_UI_PLAYWRIGHT_MODULE", "playwright")
    executable = os.environ.get("SIXTYOPS_UI_CHROMIUM_EXECUTABLE")
    if not node or not executable or not Path(executable).is_file():
        pytest.skip("Node, Playwright, and cached Chromium are required")
    probe = subprocess.run(
        [node, "-e", "require(process.argv[1]).chromium", module],
        text=True, capture_output=True, timeout=10,
    )
    if probe.returncode:
        pytest.skip("An existing Playwright package is required")

    source = TEMPLATE.read_text(encoding="utf-8")
    check_start = source.index("        async function checkCompliance(selectedIps = null) {")
    check_end = source.index("\n        // Config Policy UI", check_start)
    cell_start = source.index("        function configLastCheckedCell(ip) {")
    cell_end = source.index("\n        function configActionsCell", cell_start)
    functions = source[check_start:check_end] + "\n" + source[cell_start:cell_end]
    script = r'''
const assert=require('node:assert/strict');
const [modulePath, executablePath, functions]=JSON.parse(require('node:fs').readFileSync(0,'utf8'));
(async()=>{
 const browser=await require(modulePath).chromium.launch({executablePath});
 try {
  const page=await browser.newPage();
  await page.setContent('<button id="checkComplianceBtn">Check Compliance</button>');
  await page.evaluate(source=>{
   window.configLoaded=true; window.configLoadFailed=false;
   window.configSummary={'10.0.0.1':{last_polled_at:'2026-01-02T00:00:00',last_poll_status:'ok'}};
   window.configCompliance={}; window.activeColumnMode='config';
   window.renderTable=()=>{}; window.updateConfigStats=()=>{}; window.showToast=()=>{};
   let pollNumber=0;
   window.fetch=async url=>url.includes('refresh=true')
    ? {ok:true,json:async()=>({devices:{'10.0.0.1':{compliant:null}}})}
    : {ok:true,json:async()=>({configs:{'10.0.0.1':pollNumber++ === 0
      ? {last_polled_at:'2026-01-03T00:00:00',last_poll_status:'timeout',last_poll_error:'Timed out'}
      : {last_polled_at:'2026-01-04T00:00:00',last_poll_status:'ok'}}})};
   window.checkCompliance=new Function(`${source}; return checkCompliance;`)();
   window.configLastCheckedCell=new Function(`${source}; return configLastCheckedCell;`)();
  },functions);
  const before=await page.evaluate(()=>window.configLastCheckedCell('10.0.0.1'));
  await page.evaluate(()=>window.checkCompliance());
  const afterFailure=await page.evaluate(()=>window.configLastCheckedCell('10.0.0.1'));
  await page.evaluate(()=>window.checkCompliance());
  const afterSuccess=await page.evaluate(()=>window.configLastCheckedCell('10.0.0.1'));
  assert.match(before,/01\/02\/26/);
  assert.match(afterFailure,/01\/02\/26/);
  assert.match(afterFailure,/Poll failed/);
  assert.doesNotMatch(afterFailure,/01\/03\/26/);
  assert.match(afterSuccess,/01\/04\/26/);
  assert.doesNotMatch(afterSuccess,/Poll failed/);
 } finally {await browser.close();}
})().catch(error=>{console.error(error);process.exitCode=1;});
'''
    result = subprocess.run(
        [node, "-e", script], input=json.dumps([module, executable, functions]),
        text=True, capture_output=True, timeout=30,
    )
    assert result.returncode == 0, result.stderr
