"""Run the manual-update family guard from the monitor page."""

import json
import os
from pathlib import Path
import shutil
import subprocess
import pytest


TEMPLATE = Path(__file__).resolve().parents[1] / "updater/templates/monitor.html"


def test_manual_update_guidance_blocks_devices_without_family_firmware():
    node = shutil.which("node")
    module = os.environ.get("SIXTYOPS_UI_PLAYWRIGHT_MODULE", "playwright")
    executable = os.environ.get("SIXTYOPS_UI_CHROMIUM_EXECUTABLE")
    module_available = node and subprocess.run(
        [node, "-e", "require.resolve(process.argv[1])", module],
        capture_output=True,
        check=False,
    ).returncode == 0
    if not node or not module_available or not executable:
        pytest.skip("An existing Node/Playwright package and cached Chromium are required")

    source = TEMPLATE.read_text(encoding="utf-8")
    handler = source.split("async function triggerUpdate(type, id, mode)", 1)[1]
    guard = handler.split("const selectedFirmwareByFamily = {", 1)[1].split(
        "// Name the firmware version(s) actually being flashed", 1
    )[0]
    guard = "const selectedFirmwareByFamily = {" + guard

    script = r'''
const assert=require('node:assert/strict');
const [modulePath, executablePath, guard]=JSON.parse(require('node:fs').readFileSync(0,'utf8'));
(async()=>{
 const browser=await require(modulePath).chromium.launch({executablePath});
 try {
  const page=await browser.newPage();
  const cases=[
   {name:'30x selected, 303L missing', settings:{selected_firmware_30x:'30x.bin'}, device:{firmware_type:'TNA-303L',model:'TNA-303L'}, blocked:true},
   {name:'all families selected', settings:{selected_firmware_30x:'30x.bin',selected_firmware_303l:'303l.bin',selected_firmware_tns100:'tns.bin'}, device:{firmware_type:'TNA-303L',model:'TNA-303L'}, blocked:false},
   {name:'TNS firmware missing', settings:{selected_firmware_30x:'30x.bin'}, device:{firmware_type:'TNS-100',model:'TNS-100'}, blocked:true},
  ];
  for(const test of cases){
   const outcome=await page.evaluate(({guard,settings,device})=>{
    const ips=['192.0.2.10'];
    const fleetStatusMap=new Map([[ips[0],device]]);
    const toasts=[];
    const fwDetectType=name=>{
     const lower=String(name).toLowerCase();
     if(lower.includes('tns-100')||lower.includes('tns100'))return 'tns-100';
     if(lower.includes('303l'))return 'tna-303l';
     if(lower.includes('300')||lower.includes('30x')||lower.includes('tna-3'))return 'tna-30x';
     return 'unknown';
    };
    new Function('ips','fleetStatusMap','settings','fwDetectType','showToast',guard)(ips,fleetStatusMap,settings,fwDetectType,message=>toasts.push(message));
    return toasts;
   },{guard,settings:test.settings,device:test.device});
   assert.equal(outcome.length>0,test.blocked,`${test.name}: ${JSON.stringify(outcome)}`);
   if(test.blocked)assert.match(outcome[0],/Updates > Firmware/);
  }
 } finally {await browser.close();}
})().catch(error=>{console.error(error);process.exitCode=1;});
'''
    result = subprocess.run(
        [node, "-e", script],
        input=json.dumps([module, executable, guard]),
        text=True,
        capture_output=True,
        timeout=30,
    )
    assert result.returncode == 0, result.stderr
