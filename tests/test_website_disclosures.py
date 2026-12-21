"""Check website structure, copy-button behavior and forbidden words (#748).

Static checks always run. The browser check needs existing Node/Playwright:
set SIXTYOPS_UI_PLAYWRIGHT_MODULE and SIXTYOPS_UI_CHROMIUM_EXECUTABLE. Without
them it skips. Nothing is downloaded and every non-local request is blocked.
"""

import json
import os
from pathlib import Path
import re
import shutil
import subprocess

import pytest

ROOT = Path(__file__).resolve().parents[1]
SITE = ROOT / 'website'
PAGES = ['index.html', 'terms.html', 'privacy.html', '404.html']
FORBIDDEN = [
    'pricing', 'price', 'billing', 'stripe', 'trial', 'subscription', 'subscribe',
    'resale', 'reseller', 'customer quote', 'testimonial', 'open source', 'open-source',
    'autopilot', 'while you sleep', 'enterprise-grade', 'seamless', 'effortless',
    'robust', 'leverage', 'unlock', 'roadmap',
]


def text_of(name):
    return (SITE / name).read_text()


@pytest.mark.parametrize('page', PAGES)
def test_no_forbidden_words(page):
    body = text_of(page).lower()
    assert [w for w in FORBIDDEN if w in body] == []
    assert not re.search(r'\bmit\b', body)


@pytest.mark.parametrize('page', PAGES)
def test_no_external_resources(page):
    body = text_of(page)
    assert not re.search(r'(?:src|href)="(?:https?:)?//(?!github\.com|raw\.githubusercontent\.com)', body)
    assert 'cdn.' not in body and 'fonts.g' not in body and 'alpine' not in body.lower()


def test_main_js_is_small_and_copy_only():
    js = (SITE / 'assets/js/main.js').read_text()
    assert len(js.splitlines()) <= 40
    assert 'fetch(' not in js and 'XMLHttpRequest' not in js


def test_index_structure():
    html = text_of('index.html')
    assert html.index('class="skip"') < html.index('<header')
    for section in ('top', 'features', 'vendors', 'safety', 'agents', 'setup'):
        assert f'<section id="{section}"' in html
    assert '<caption>' in html and html.count('scope="row"') >= 9
    assert 'Elastic License 2.0' in html
    ids = re.findall(r'id="([^"]+)"', html)
    assert len(ids) == len(set(ids))
    buttons = re.findall(r'data-copy="(#[^"]+)"', html)
    assert len(buttons) == 3 and all(f'id="{b[1:]}"' in html for b in buttons)
    assert html.count('aria-live="polite"') == 3


def test_vendor_table_matches_registry():
    registry = (ROOT / 'rust/src/devices/registry.rs').read_text()
    html = text_of('index.html')
    flags = {}
    for block in re.findall(r'ModelSpec \{([^{}]*)\},', registry):
        model = re.search(r'model: ("[^"]+"|\w+)', block).group(1).strip('"')
        flags[model] = dict(re.findall(r'supports_(\w+): (true|false)', block))
    assert flags['TNA-303L-65']['firmware'] == 'true'
    assert flags['TNS_100']['firmware'] == 'false'
    assert flags['TNA-301']['firmware'] == flags['TNA-303X']['firmware'] == 'true'
    for model in ('ePMP AC', 'ePMP AX', 'Wave-Nano', 'Wave-AP', 'Wave-AP-Micro'):
        assert flags[model]['config_write'] == 'false'

    def last_cell(name):
        return re.search(rf'<th scope="row">{name}</th>.*?<td[^>]*>([^<]*)</td></tr>', html).group(1)
    assert last_cell('Tachyon TNA-303L-65') == 'Yes (lab-verified)'
    assert last_cell('Ubiquiti Wave-AP') == 'No'
    for row, model in (
        ('Tachyon TNA-301, TNA-303X', 'TNA-301'),
        ('Tachyon TNA-301, TNA-303X', 'TNA-303X'),
        ('Tachyon TNA-303L-65', 'TNA-303L-65'),
        ('Tachyon TNS-100 switch', 'TNS_100'),
        ('Cambium ePMP AC', 'ePMP AC'),
        ('Cambium ePMP AX', 'ePMP AX'),
        ('Ubiquiti Wave-AP-Micro', 'Wave-AP-Micro'),
        ('Ubiquiti Wave-Nano', 'Wave-Nano'),
        ('Ubiquiti Wave-AP', 'Wave-AP'),
        ('MikroTik CHR, hEX S \\(E60iUGS\\)', 'CHR'),
        ('MikroTik CHR, hEX S \\(E60iUGS\\)', 'E60iUGS'),
    ):
        proven = flags[model]['firmware'] == 'true'
        assert (last_cell(row) == 'Yes (lab-verified)') == proven, model
    for model in ('Cambium ePMP AX', 'Ubiquiti Wave-Nano'):
        assert last_cell(model) == 'Lab only'


@pytest.mark.parametrize('width,height', [(390, 844), (1440, 900)])
def test_copy_buttons_in_browser(width, height):
    node = shutil.which('node')
    executable = os.environ.get('SIXTYOPS_UI_CHROMIUM_EXECUTABLE')
    if not node or not executable:
        pytest.skip('Existing Node/Playwright and cached Chromium are required')
    script = r'''
const fs=require('node:fs'),path=require('node:path'),assert=require('node:assert/strict');
const [modulePath,executablePath,root,width,height]=JSON.parse(fs.readFileSync(0,'utf8'));
const types={'.html':'text/html','.css':'text/css','.js':'application/javascript','.svg':'image/svg+xml'};
(async()=>{
 const browser=await require(modulePath).chromium.launch({executablePath,args:['--host-resolver-rules=MAP * ~NOTFOUND']});
 try{
  const page=await browser.newPage({viewport:{width,height},serviceWorkers:'block'}),blocked=[],errors=[],origin='http://website.invalid';
  page.on('pageerror',e=>errors.push(e.message));
  await page.route('**/*',r=>{
   const u=new URL(r.request().url());
   const file=path.join(root,'website',u.pathname==='/'?'index.html':u.pathname);
   if(u.origin===origin&&fs.existsSync(file))return r.fulfill({contentType:types[path.extname(file)],body:fs.readFileSync(file)});
   blocked.push(r.request().url());return r.abort();
  });
  await page.goto(origin+'/');
  const buttons=page.locator('[data-copy]');assert.equal(await buttons.count(),3);
  for(let i=0;i<3;i++){
   const b=buttons.nth(i);await b.focus();
   assert(await b.evaluate(e=>{const s=getComputedStyle(e);return e.matches(':focus-visible')&&parseFloat(s.outlineWidth)>0}));
   assert((await b.boundingBox()).height>=44);
   await page.keyboard.press('Enter');
   const status=b.locator('xpath=..').locator('[aria-live]');
   await page.waitForFunction(el=>el.textContent.length>0,await status.elementHandle());
  }
  assert.deepEqual(blocked,[]);assert.deepEqual(errors,[]);
 }finally{await browser.close();}
})().catch(e=>{console.error(e);process.exitCode=1;});
'''
    result = subprocess.run([node, '-e', script], input=json.dumps([
        os.environ.get('SIXTYOPS_UI_PLAYWRIGHT_MODULE', 'playwright'), executable,
        str(ROOT), width, height]), text=True, capture_output=True, timeout=60)
    assert result.returncode == 0, result.stderr
