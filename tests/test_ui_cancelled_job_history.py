"""Check that the By Job view displays cancelled device counts."""

import json
import os
from pathlib import Path
import shutil
import subprocess

import pytest

ROOT = Path(__file__).resolve().parents[1]


def test_job_history_shows_cancelled_count_in_browser():
    node = shutil.which("node")
    module = os.environ.get("SIXTYOPS_UI_PLAYWRIGHT_MODULE", "playwright")
    executable = os.environ.get("SIXTYOPS_UI_CHROMIUM_EXECUTABLE")
    if not node or not executable:
        pytest.skip("An existing Node/Playwright package and cached Chromium are required")

    source = (ROOT / "updater/templates/monitor.html").read_text(encoding="utf-8")
    start = source.index("        async function loadJobHistory(append = false) {")
    end = source.index("\n        async function toggleJobDetail", start)
    function = source[start:end]
    script = r'''
const assert=require('node:assert/strict');
const [modulePath, executablePath, loadJobHistory]=JSON.parse(require('node:fs').readFileSync(0,'utf8'));
(async()=>{
 const browser=await require(modulePath).chromium.launch({executablePath});
 try {
  const page=await browser.newPage();
  await page.setContent('<input id="historyFilterStatus"><input id="historyFilterFrom"><input id="historyFilterTo"><table><thead><tr><th>Time</th><th>Job ID</th><th>Duration</th><th>Success</th><th>Failed</th><th>Skipped</th><th>Cancelled</th><th>Bank Mode</th></tr></thead><tbody id="jobHistoryTableBody"></tbody></table>');
  await page.evaluate(async source=>{
   window.jobHistoryOffset=0;
   window.jobHistoryTotal=1;
   window.jobHistoryLoaded=false;
   window.setHidden=()=>{};
   window.fetch=async()=>({ok:true,status:200,json:async()=>({jobs:[{
    job_id:'cancelled-job',completed_at:null,duration:0,success_count:2,
    failed_count:0,skipped_count:1,cancelled_count:3,bank_mode:'single'
   }],total:1,page:1,per_page:100,offset:0})});
   window.parseTimestampToDate=()=>null;
   window.escapeHtml=value=>String(value??'');
   window.runLoadJobHistory=new Function(`${source}; return loadJobHistory;`)();
   await window.runLoadJobHistory();
  },loadJobHistory);
  const row=page.locator('#jobHistoryTableBody tr');
  assert.equal(await row.locator('td').count(),8);
  assert.equal(await row.locator('td').nth(6).textContent(),'3');
  assert.equal(await page.locator('thead').getByText('Cancelled',{exact:true}).count(),1);
 } finally {await browser.close();}
})().catch(error=>{console.error(error);process.exitCode=1;});
'''
    result = subprocess.run(
        [node, "-e", script],
        input=json.dumps([module, executable, function]),
        text=True,
        capture_output=True,
        timeout=30,
    )
    assert result.returncode == 0, result.stderr
