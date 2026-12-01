"""Check mobile header width and dialog alignment in Chromium."""

import json
import os
from pathlib import Path
import shutil
import subprocess

import pytest


TEMPLATE = Path(__file__).resolve().parents[1] / "updater/templates/monitor.html"


def test_mobile_header_fits_and_dialog_is_centered():
    node = shutil.which("node")
    module = os.environ.get("SIXTYOPS_UI_PLAYWRIGHT_MODULE", "playwright")
    executable = os.environ.get("SIXTYOPS_UI_CHROMIUM_EXECUTABLE")
    if not node or not executable or not Path(executable).is_file():
        pytest.skip("Node, Playwright, and cached Chromium are required")
    resolved = subprocess.run(
        [node, "-e", "require.resolve(process.argv[1])", module],
        capture_output=True,
        text=True,
        timeout=10,
    )
    if resolved.returncode:
        pytest.skip("Playwright is not installed")

    source = TEMPLATE.read_text(encoding="utf-8")
    style = source.split("<style>", 1)[1].split("</style>", 1)[0]
    header = source.split('<div class="header">', 1)[1].split(
        '\n    <div class="connection-status"', 1
    )[0]
    html = (
        "<style>" + style + "</style><div class=header>" + header
        + '\n    <div class="connection-status" id="connectionStatus">Connected</div>'
        + '<div class="backup-overlay open"><div class="backup-modal" id="mobileDialog">Dialog</div></div>'
    )
    script = r'''
const assert=require('node:assert/strict');
const [modulePath,executablePath,html]=JSON.parse(require('node:fs').readFileSync(0,'utf8'));
(async()=>{
 const browser=await require(modulePath).chromium.launch({executablePath:executablePath});
 try {
  const page=await browser.newPage({viewport:{width:390,height:844}});
  await page.setContent(html);
  const geometry=await page.evaluate(()=>{
   const header=document.querySelector('.header').getBoundingClientRect();
   const dialog=document.querySelector('#mobileDialog').getBoundingClientRect();
   return {viewport:innerWidth,scrollWidth:document.documentElement.scrollWidth,
    headerRight:header.right,dialogCenter:dialog.left+dialog.width/2};
  });
  assert.equal(geometry.scrollWidth,geometry.viewport,JSON.stringify(geometry));
  assert.ok(geometry.headerRight<=geometry.viewport,JSON.stringify(geometry));
  assert.ok(Math.abs(geometry.dialogCenter-geometry.viewport/2)<=1,JSON.stringify(geometry));
 } finally {await browser.close();}
})().catch(error=>{console.error(error);process.exitCode=1;});
'''
    result = subprocess.run(
        [node, "-e", script],
        input=json.dumps([module, executable, html]),
        text=True,
        capture_output=True,
        timeout=30,
    )
    assert result.returncode == 0, result.stderr
