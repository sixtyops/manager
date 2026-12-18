"""Measure website link and button contrast in light and dark schemes (#748).

Needs existing Node/Playwright: set SIXTYOPS_UI_PLAYWRIGHT_MODULE and
SIXTYOPS_UI_CHROMIUM_EXECUTABLE. Without them the browser test skips. The page
loads only local files; all other requests are blocked. Optional
SIXTYOPS_UI_EVIDENCE_DIR stores screenshots.
"""

import json
import os
from pathlib import Path
import shutil
import subprocess

import pytest

ROOT = Path(__file__).resolve().parents[1]


@pytest.mark.parametrize('surface', ['index', 'privacy', 'terms', '404'])
@pytest.mark.parametrize('scheme', ['light', 'dark'])
@pytest.mark.parametrize('width,height', [(390, 844), (1440, 900)])
def test_actual_website_control_contrast(surface, scheme, width, height):
    node = shutil.which('node')
    executable = os.environ.get('SIXTYOPS_UI_CHROMIUM_EXECUTABLE')
    if not node or not executable:
        pytest.skip('Existing Node/Playwright and cached Chromium are required')
    script = r'''
const fs=require('node:fs'),path=require('node:path'),assert=require('node:assert/strict');
const [modulePath,executablePath,root,surface,scheme,width,height,evidence]=JSON.parse(fs.readFileSync(0,'utf8'));
const types={'.html':'text/html','.css':'text/css','.js':'application/javascript','.svg':'image/svg+xml'};
const rgb=s=>{const n=s.match(/[\d.]+/g).map(Number);return s.startsWith('color(srgb')?n.slice(0,3).map(v=>v*255):n};
const lum=s=>rgb(s).slice(0,3).map(v=>{v/=255;return v<=0.04045?v/12.92:((v+0.055)/1.055)**2.4}).reduce((n,v,i)=>n+v*[0.2126,0.7152,0.0722][i],0);
const ratio=(a,b)=>{const x=lum(a),y=lum(b);return(Math.max(x,y)+0.05)/(Math.min(x,y)+0.05)};
(async()=>{
 const browser=await require(modulePath).chromium.launch({executablePath,args:['--host-resolver-rules=MAP * ~NOTFOUND']});
 try{
  const page=await browser.newPage({viewport:{width,height},colorScheme:scheme,serviceWorkers:'block'}),blocked=[],origin='http://website.invalid';
  await page.route('**/*',r=>{
   const u=new URL(r.request().url());
   const file=path.join(root,'website',u.pathname==='/'?'index.html':u.pathname);
   if(u.origin===origin&&fs.existsSync(file))return r.fulfill({contentType:types[path.extname(file)],body:fs.readFileSync(file)});
   blocked.push(r.request().url());return r.abort();
  });
  await page.goto(origin+'/'+surface+'.html');
  const items=await page.evaluate(()=>[...document.querySelectorAll('a,button,.muted,.eyebrow,td,th,p')].filter(e=>e.offsetParent&&e.textContent.trim()).map((e,i)=>{
   e.dataset.m=i;const s=getComputedStyle(e);let p=e,bg;
   while(p){const v=getComputedStyle(p).backgroundColor;if(v!=='rgba(0, 0, 0, 0)'&&!v.endsWith(', 0)')){bg=v;break}p=p.parentElement}
   const link=e.matches('a,button');
   return{text:e.textContent.trim().slice(0,30),fg:s.color,bg,link,box:e.matches('.btn')?e.getBoundingClientRect().height:null};
  }));
  const bad=[];
  for(const m of items){
   if(m.bg&&ratio(m.fg,m.bg)<4.5)bad.push({...m,contrast:ratio(m.fg,m.bg)});
  }
  assert.deepEqual(bad,[],'low contrast');
  for(const b of await page.locator('a.btn,button.btn').all())assert((await b.boundingBox()).height>=44);
  if(evidence){fs.mkdirSync(evidence,{recursive:true});await page.screenshot({path:path.join(evidence,`site-${surface}-${scheme}-${width}.png`)})}
  assert.deepEqual(blocked,[]);
 }finally{await browser.close()}
})().catch(e=>{console.error(e);process.exitCode=1});
'''
    result = subprocess.run([node, '-e', script], input=json.dumps([
        os.environ.get('SIXTYOPS_UI_PLAYWRIGHT_MODULE', 'playwright'), executable,
        str(ROOT), surface, scheme, width, height, os.environ.get('SIXTYOPS_UI_EVIDENCE_DIR'),
    ]), text=True, capture_output=True, timeout=60)
    assert result.returncode == 0, result.stderr


def _channels(hex_color):
    h = hex_color.lstrip('#')
    return [int(h[i:i + 2], 16) / 255 for i in (0, 2, 4)]


def _ratio(a, b):
    def lum(c):
        return sum(w * (v / 12.92 if v <= 0.04045 else ((v + 0.055) / 1.055) ** 2.4)
                   for w, v in zip((0.2126, 0.7152, 0.0722), _channels(c)))
    x, y = sorted((lum(a), lum(b)), reverse=True)
    return (x + 0.05) / (y + 0.05)


@pytest.mark.parametrize('fg,bg', [
    ('#135add', '#ffffff'), ('#52617a', '#ffffff'), ('#121d33', '#f3f5f9'), ('#ffffff', '#135add'),
    ('#52617a', '#f3f5f9'), ('#e6e6e6', '#1c1c1c'), ('#adadad', '#1c1c1c'), ('#000000', '#e6e6e6'),
    ('#adadad', '#000000'),
])
def test_token_pairs_meet_aa(fg, bg):
    """Token pairs from site.css meet WCAG AA without a browser."""
    assert _ratio(fg, bg) >= 4.5
