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
