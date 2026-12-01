"""Check CPE chart selection and return behavior in the monitor template."""

import json
import os
from pathlib import Path
import shutil
import subprocess

import pytest

TEMPLATE = Path(__file__).resolve().parents[1] / "updater/templates/monitor.html"


def test_chart_cpe_selection_returns_to_all_cpes_without_reload():
    node = shutil.which("node")
    module = os.environ.get("SIXTYOPS_UI_PLAYWRIGHT_MODULE", "playwright")
    executable = os.environ.get("SIXTYOPS_UI_CHROMIUM_EXECUTABLE")
    if not node or not executable or not Path(executable).is_file():
        pytest.skip("Node, Playwright, and cached Chromium are required")
    probe = subprocess.run(
        [node, "-e", "require.resolve(process.argv[1])", module],
        capture_output=True, check=False, timeout=10,
    )
    if probe.returncode:
        pytest.skip("An existing Playwright package is required")

    source = TEMPLATE.read_text(encoding="utf-8")
    select_start = source.index("        function selectCPE(ip) {")
    select_end = source.index("\n        function selectSwitch", select_start)
    select_functions = source[select_start:select_end]
    collect_start = source.index("        function shCollectCpes() {")
    collect_end = source.index("\n        function shBuildRainChart", collect_start)
    collect_function = source[collect_start:collect_end]
    click_start = source.index("                    onClick: (e, els) => {", source.index("function shBuildRainChart"))
    click_end = source.index("\n                    },", click_start) + len("\n                    }")
    chart_click = source[click_start:click_end].strip().removeprefix("onClick: ")
    pointer_start = source.index("canvas.onpointerdown = event =>", source.index("function updateChart()"))
    pointer_end = source.index("\n", pointer_start)
    pointer_handler = source[pointer_start:pointer_end].removeprefix("canvas.onpointerdown = ").removesuffix(";")
    key_start = source.index("        document.addEventListener('keydown', event => {", select_end - 200)
    key_end = source.index("\n        });", key_start) + len("\n        });")
    key_handler = source[key_start:key_end]

    script = r'''
const assert=require('node:assert/strict');
const [modulePath, executablePath, selectFunctions, collectFunction, chartClick, pointerHandler, keyHandler]=JSON.parse(require('node:fs').readFileSync(0,'utf8'));
(async()=>{
 const browser=await require(modulePath).chromium.launch({executablePath});
 try {
  const page=await browser.newPage();
  await page.setContent('<style>.hidden{display:none}</style><button id="showAllCpesBtn" class="hidden" type="button" onclick="clearCPESelection()">Show all CPEs</button><canvas id="signalChart"></canvas><div id="cpeRows"></div>');
  await page.evaluate(({selectFunctions,collectFunction,chartClick,pointerHandler,keyHandler})=>{
   const cpes=[{ip:'192.0.2.10',primary_signal:-50},{ip:'192.0.2.11',primary_signal:-60}];
   window.selectedNode={type:'all'};
   window.topology={sites:[{id:1,aps:[{ip:'192.0.2.1',cpes}]}]};
   const index=new Map(cpes.map(cpe=>[cpe.ip,{cpe,ap:topology.sites[0].aps[0]}]));
   window.findCPE=ip=>index.get(ip)||null;
   window.renderTable=()=>{document.querySelector('#cpeRows').textContent=shCollectCpes().cpes.map(c=>c.ip).join(',');document.querySelector('#showAllCpesBtn').classList.toggle('hidden',selectedNode.type!=='cpe');};
   window.updateChart=()=>{}; window.highlightChartPoint=()=>{};
   const api=new Function(`${collectFunction}; ${selectFunctions}; return {selectCPE,clearCPESelection,shCollectCpes};`)();
   window.selectCPE=api.selectCPE; window.clearCPESelection=api.clearCPESelection;
   window.shCollectCpes=api.shCollectCpes;
   const click=new Function(`return (${chartClick});`)();
   const canvas=document.querySelector('#signalChart');
   window.shChartPointerDown=null;
   canvas.onpointerdown=new Function(`return (${pointerHandler});`)();
   canvas.addEventListener('click', event=>click({native:event},[]));
   window.clickChartPoint=ip=>click({},ip ? [{element:{$context:{raw:{cpe:{ip}}}}}] : []);
       new Function(keyHandler)();
  },{selectFunctions,collectFunction,chartClick,pointerHandler,keyHandler});
  await page.evaluate(()=>clickChartPoint('192.0.2.10'));
  assert.equal(await page.locator('#cpeRows').textContent(),'192.0.2.10');
  assert.equal(await page.locator('#showAllCpesBtn').isVisible(),true);
  const beforeUrl=page.url();
  await page.locator('#showAllCpesBtn').click();
  assert.equal(await page.locator('#cpeRows').textContent(),'192.0.2.10,192.0.2.11');
  assert.equal(await page.locator('#showAllCpesBtn').isVisible(),false);
  assert.equal(page.url(),beforeUrl);
  await page.evaluate(()=>clickChartPoint('192.0.2.11'));
  await page.evaluate(()=>{
   const canvas=document.querySelector('#signalChart');
   canvas.dispatchEvent(new PointerEvent('pointerdown',{clientX:10,clientY:10,bubbles:true}));
   canvas.dispatchEvent(new PointerEvent('pointermove',{clientX:30,clientY:30,bubbles:true}));
   canvas.dispatchEvent(new PointerEvent('pointerup',{clientX:30,clientY:30,bubbles:true}));
   canvas.dispatchEvent(new MouseEvent('click',{clientX:30,clientY:30,bubbles:true}));
  });
  assert.equal(await page.locator('#cpeRows').textContent(),'192.0.2.11');
  await page.evaluate(()=>{
   const canvas=document.querySelector('#signalChart');
   canvas.dispatchEvent(new PointerEvent('pointerdown',{clientX:30,clientY:30,bubbles:true}));
   canvas.dispatchEvent(new PointerEvent('pointerup',{clientX:30,clientY:30,bubbles:true}));
   canvas.dispatchEvent(new MouseEvent('click',{clientX:30,clientY:30,bubbles:true}));
  });
  assert.equal(await page.locator('#cpeRows').textContent(),'192.0.2.10,192.0.2.11');
  assert.equal(await page.locator('#showAllCpesBtn').isVisible(),false);
  await page.evaluate(()=>clickChartPoint('192.0.2.11'));
  await page.keyboard.press('Escape');
  assert.equal(await page.locator('#cpeRows').textContent(),'192.0.2.10,192.0.2.11');
  await page.evaluate(()=>clickChartPoint('192.0.2.10'));
  await page.evaluate(()=>clickChartPoint('192.0.2.10'));
  assert.equal(await page.locator('#cpeRows').textContent(),'192.0.2.10,192.0.2.11');
 } finally {await browser.close();}
})().catch(error=>{console.error(error);process.exitCode=1;});
'''
    result = subprocess.run(
        [node, "-e", script],
        input=json.dumps([module, executable, select_functions, collect_function, chart_click, pointer_handler, key_handler]),
        text=True, capture_output=True, timeout=30,
    )
    assert result.returncode == 0, result.stderr
