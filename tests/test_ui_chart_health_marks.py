"""Render both signal-health charts and check their state marks in Chromium."""

import json
import os
from pathlib import Path
import re
import shutil
import subprocess

import pytest

ROOT = Path(__file__).resolve().parents[1]
TEMPLATE = ROOT / "updater/templates/monitor.html"


def _function(source, name):
    import re

    match = re.search(rf"^        function {name}\(.*?^        }}", source, re.M | re.S)
    assert match, f"missing {name} in monitor template"
    return match.group(0)


def test_both_chart_views_render_agreed_health_marks(tmp_path):
    node = shutil.which("node")
    module = os.environ.get("SIXTYOPS_UI_PLAYWRIGHT_MODULE", "playwright")
    executable = os.environ.get("SIXTYOPS_UI_CHROMIUM_EXECUTABLE")
    if not node:
        pytest.skip("Node.js is required for this browser test")
    if not executable or not Path(executable).is_file():
        pytest.skip("A Chromium executable is required for this browser test")
    probe = subprocess.run([node, "-e", "require(process.argv[1]).chromium", module],
                           capture_output=True, text=True, timeout=10)
    if probe.returncode:
        pytest.skip("Playwright is not installed")

    source = TEMPLATE.read_text(encoding="utf-8")
    code = "\n".join(_function(source, name) for name in (
        "shBuildRainChart", "shBuildDistanceChart", "shRenderLegend", "shHealthMark"
    ))
    # Include the actual template's chart helpers and state constants.
    start = source.index("        const SH_CLIMATES = {")
    end = source.index("        const shClamp01", start)
    helpers = source[start:end] + "\n" + source[source.index("        function shHealthFromRain", start):source.index("\n        const shMarginLinesPlugin", start)]
    colors = ""
    script = r'''
const fs=require('node:fs');
const [modulePath, executablePath, code, helpers, colors, chartPath, screenshots]=JSON.parse(fs.readFileSync(0,'utf8'));
(async()=>{
 const browser=await require(modulePath).chromium.launch({executablePath});
 try {
  const page=await browser.newPage({viewport:{width:1440,height:900},deviceScaleFactor:1});
  await page.setContent('<style>:root{--info-text:#1D4ED8;--text-dim:#6B7280;--text:#374151}.signal-good{color:var(--text)}body{font:14px Arial;margin:24px;color:#1f2937}.chart{width:1392px;height:560px}canvas{width:100%;height:100%}</style><span class="signal-good" id="signal-reading">-55 dBm</span><h1 id="title"></h1><div class="chart"><canvas id="plot"></canvas></div><div id="chartLegend"></div><div id="tooltip-marks"></div>');
  await page.addScriptTag({path:chartPath});
  const result=await page.evaluate(({code,helpers,colors,screenshots})=>{
   const data=[
    {ip:'192.0.2.1',link_distance:5,max_rain_mm_hr:60,primary_signal:-45,signal_health:'green'},
    {ip:'192.0.2.2',link_distance:10,max_rain_mm_hr:20,primary_signal:-55,signal_health:'yellow'},
    {ip:'192.0.2.3',link_distance:15,max_rain_mm_hr:8,primary_signal:-68,signal_health:'red'},
    {ip:'192.0.2.4',link_distance:20,max_rain_mm_hr:null,primary_signal:-62,signal_health:'yellow'},
   ];
   const offline=[{ip:'192.0.2.10'}];
   const context={Chart, document, HEALTH_LABEL:{green:'Survives local storms',yellow:'Survives heavy rain',red:'May drop in heavy rain',signal:'Signal only — no rain estimate'},
    SH_Y_MAX_RAIN:250,SH_MCS1_FLOOR:-70,SH_SIG_MIN:-75,SH_SIG_MAX:-35,SH_RAIN_MAX:100,SH_Y_AXIS_W:72,
    shCollectCpes:()=>({cpes:data,offlineAps:offline}), shActiveClimate:()=>({r999:12,r9999:42}),
    shExternalTooltip:()=>{}, shMarginLinesPlugin:{id:'margin'}, shHoveredCpe:null,
    shSetHoveredCpe:()=>{}, selectCPE:()=>{}, shView:'rain'};
   const setup=new Function('ctx',`const Chart=ctx.Chart, document=ctx.document, HEALTH_LABEL=ctx.HEALTH_LABEL;\nconst shCollectCpes=ctx.shCollectCpes, shActiveClimate=ctx.shActiveClimate, shExternalTooltip=ctx.shExternalTooltip, shMarginLinesPlugin=ctx.shMarginLinesPlugin, shSetHoveredCpe=ctx.shSetHoveredCpe, selectCPE=ctx.selectCPE; let chart=null;\n${helpers}\n${colors}\n${code}\nreturn {shBuildRainChart,shBuildDistanceChart,shRenderLegend,shHealthMark,shColorFor,shBorderFor,shPointStyleFor,setView:v=>shView=v};`);
   const build=setup(context);
   const tooltipMarks=['green','yellow','red'].map(h=>build.shHealthMark(h));
   document.querySelector('#tooltip-marks').innerHTML=tooltipMarks.join('');
   if(!tooltipMarks[0].includes('<circle') || !tooltipMarks[1].includes('<path') || !tooltipMarks[2].includes('<rect')) throw new Error('tooltip state marks must use circle, triangle, and square');
   if(getComputedStyle(document.querySelector('#signal-reading')).color!=='rgb(55, 65, 81)') throw new Error('healthy signal reading text must stay neutral');
   const states=['green','yellow','red','signal','offline'];
   const expected={green:['#10b981','#FFFFFF','circle'],yellow:['#f59e0b','#FFFFFF','triangle'],red:['#dc2626','#FFFFFF','rect'],signal:['#6b7280','#FFFFFF','circle'],offline:['#FFFFFF','#374151','rect']};
   window.chartHealthDraw=(name)=>{
    build.setView(name==='rain'?'rain':'distance');
    const make=name==='rain'?build.shBuildRainChart:build.shBuildDistanceChart;
    const cfg=make();
    for(const h of states){
     const dataset=h==='offline'?cfg.data.datasets[1]:cfg.data.datasets[0];
     const raw=h==='offline'?{h:'offline'}:{h};
     const actual=[typeof dataset.backgroundColor==='function'?dataset.backgroundColor({raw}):dataset.backgroundColor,
      typeof dataset.borderColor==='function'?dataset.borderColor({raw}):dataset.borderColor,
      typeof dataset.pointStyle==='function'?dataset.pointStyle({raw}):dataset.pointStyle];
     if(JSON.stringify(actual)!==JSON.stringify(expected[h])) throw new Error(`${name} ${h}: ${JSON.stringify(actual)}`);
     if(h!=='offline' && dataset.borderWidth!==1.5) throw new Error(`${name} ${h} ring is not 1.5px`);
     if(h==='offline' && dataset.borderWidth!==2) throw new Error(`${name} offline ring is not 2px`);
    }
    if(window.currentHealthChart) window.currentHealthChart.destroy();
    const neutralColor='#374151';
    const axes=cfg.options.scales;
    for(const axis of Object.values(axes)) if(axis.title.color!==neutralColor) throw new Error(`${name} axis title must use neutral text`);
    if(name==='signal' && cfg.options.plugins.annotation.annotations.floor.label.color!==neutralColor) throw new Error('MCS1 floor label must use neutral text');
    window.currentHealthChart=new Chart(document.querySelector('#plot').getContext('2d'),cfg);
    document.querySelector('#title').textContent=name==='rain'?'Rain Fade':'Distance / Signal';
    build.shRenderLegend();
    const marks=[...document.querySelectorAll('#chartLegend svg')].map(svg=>svg.innerHTML);
    for(const fragment of ['#10b981','#f59e0b','#dc2626','#374151'])
     if(!marks.some(mark=>mark.includes(fragment))) throw new Error(`${name} legend missing ${fragment}`);
    const legendMarkup=marks.join('');
    const expectedLegend=[['#10b981','<circle'],['#f59e0b','<path'],['#dc2626','<rect']];
    for(const [color,shape] of expectedLegend){
     const mark=marks.find(mark=>mark.includes(color));
     if(!mark || !mark.includes(shape) || !mark.includes('stroke="#FFFFFF"') || !mark.includes('stroke-width="1.5"'))
      throw new Error(`${name} legend ${color} must have the correct shape and 1.5px white ring`);
    }
    if(name==='signal'){
     const grayDots=[...document.querySelectorAll('#chartLegend .dot')];
     if(grayDots.length!==1 || !grayDots[0].parentElement.classList.contains('signal-only')) throw new Error('grey legend dot must mark only Signal only');
     if(getComputedStyle(grayDots[0]).backgroundColor!=='rgb(107, 114, 128)') throw new Error('Signal only legend dot must be grey');
    }
    if(name==='rain'){
     const a=cfg.options.plugins.annotation.annotations;
     if(a.mark99.borderDash.join(',')===a.mark9999.borderDash.join(',')) throw new Error('rain thresholds must use different dash patterns');
     if(a.bandGreen.backgroundColor!=='rgba(209,250,229,0.35)' || a.bandYellow.backgroundColor!=='rgba(254,243,199,0.35)' || a.bandRed.backgroundColor!=='rgba(254,226,226,0.35)') throw new Error('rain bands must use the agreed faint colors');
     if(a.mark99.borderColor!=='#d97706' || a.mark9999.borderColor!=='#10b981') throw new Error('rain threshold lines must use yellow and green');
    }
   };
   window.chartHealthDraw('rain');
   return {expected};
  },{code,helpers,colors});
  console.log(JSON.stringify(result));
 } finally {await browser.close();}
})().catch(error=>{console.error(error);process.exitCode=1;});
'''
    # Keep screenshot calls in Node so the captured page includes rendered Chart.js canvases.
    script = script.replace("},{code,helpers,colors});\n  console.log", "},{code,helpers,colors});\n  for(const name of ['rain','signal']) { await page.evaluate(name=>window.chartHealthDraw(name),name); await page.screenshot({path:screenshots[name],fullPage:true}); }\n  console.log")
    payload = [module, executable, code, helpers, colors,
               str(ROOT / "static/vendor/chart.umd.js"),
               {"rain": "/tmp/936-rain.png", "signal": "/tmp/936-signal.png"}]
    result = subprocess.run([node, "-e", script], input=json.dumps(payload),
                            text=True, capture_output=True, timeout=60)
    assert result.returncode == 0, result.stderr

    healthy_tokens = {
        ".row-status-dot.green": "--success",
        ".cpop.h-green .cpop-badge": "--success-bg",
        ".cpop-bar-fill.green": "--success",
        ".device-icon.cpe.green": "--success",
    }
    for selector, token in healthy_tokens.items():
        assert re.search(
            re.escape(selector).replace(r"\ ", r"\s+") + rf"\s*\{{[^}}]*var\({re.escape(token)}\)", source, re.S
        ), f"{selector} must use the healthy green token"


def test_chart_neutral_labels_use_a_canvas_colour():
    source = TEMPLATE.read_text(encoding="utf-8")
    for label in ("Distance (m)", "Survives rain up to (mm/hr)", "Signal (dBm)", "MCS1 floor", "99.99% storm:"):
        match = re.search(r"(?:text: |content: )'" + re.escape(label) + r"[^']*'[^\n]*color: '([^']+)'", source)
        assert match, f"missing neutral colour for {label}"
        assert match.group(1) == "#374151", f"{label} must use the neutral canvas colour"
