"""Check that the Manager pages render with seeded data and key elements."""

import json
import os
import re
from pathlib import Path
import shutil
import subprocess

import pytest

ROOT = Path(__file__).resolve().parents[1]

# Panel and control ids that the UI scripts look up by id.
MONITOR_IDS = (
    "modeTabFw",
    "modeTabCfg",
    "deviceFilterSummary",
    "drawerPanel",
    "settingsPanel-system",
    "settingsPanel-notifications",
    "settingsPanel-access",
    "settingsPanel-about",
)

STATIC_REF = re.compile(r"""<(?:script|link)\b[^>]*\b(?:src|href)=["'](/static/[^"'?#]+)""")
TEMPLATE_ERROR_MARKERS = ("Traceback", "UndefinedError", "TemplateSyntaxError", "{{", "{%")


def _seed(db):
    db.execute("INSERT INTO tower_sites (id, name) VALUES (1, 'Tower-Alpha')")
    db.execute(
        "INSERT INTO access_points (ip, tower_site_id, username, password, model, firmware_version, enabled) "
        "VALUES ('10.0.0.1', 1, 'admin', 'x', 'TNA-301', '1.0.0', 1)"
    )
    db.commit()


def test_monitor_page_renders_with_seeded_data(authed_client, mock_db):
    _seed(mock_db)
    response = authed_client.get("/")
    assert response.status_code == 200
    assert "text/html" in response.headers["content-type"]
    html = response.text
    for marker in TEMPLATE_ERROR_MARKERS[:3]:
        assert marker not in html
    for element_id in MONITOR_IDS:
        assert f'id="{element_id}"' in html, f"missing element id {element_id}"


def test_config_help_describes_enabled_policy_push_from_real_template():
    html = (ROOT / "updater/templates/monitor.html").read_text(encoding="utf-8")
    help_text = re.search(r'<p[^>]*>A config push applies enabled policies to matching settings on the device\.</p>', html)

    assert help_text, "Config help must describe what an enabled policy does on push"
    assert "Enforced policies" not in html


def test_midnight_end_hour_loads_and_saves_in_browser():
    node = shutil.which("node")
    module = os.environ.get("SIXTYOPS_UI_PLAYWRIGHT_MODULE", "playwright")
    executable = os.environ.get("SIXTYOPS_UI_CHROMIUM_EXECUTABLE")
    if not node or not executable or not Path(executable).is_file():
        pytest.skip("Node, Playwright, and cached Chromium are required")
    resolved = subprocess.run(
        [node, "-e", "require.resolve(process.argv[1])", module],
        capture_output=True, text=True, timeout=10,
    )
    if resolved.returncode:
        pytest.skip("Playwright is not installed")

    source = (ROOT / "updater/templates/monitor.html").read_text(encoding="utf-8")
    loader = re.search(
        r"document\.getElementById\('drawerEndHour'\)\.value = s\.schedule_end_hour \|\| '4';",
        source,
    )
    saver = re.search(
        r"schedule_end_hour: document\.getElementById\('drawerEndHour'\)\.value,",
        source,
    )
    assert loader and saver, "the settings loader and save payload must use the end-hour control"
    option = re.search(
        r'<option value="0">12 AM</option>',
        source[source.index('id="drawerEndHour"'):source.index('</select>', source.index('id="drawerEndHour"'))],
    )
    assert option, "the end-hour selector must offer midnight"

    script = r'''
const assert=require('node:assert/strict');
const [modulePath, executablePath, loadCode, saveCode]=JSON.parse(require('node:fs').readFileSync(0,'utf8'));
(async()=>{
 const browser=await require(modulePath).chromium.launch({executablePath});
 try {
  const page=await browser.newPage();
  await page.setContent('<select id="drawerEndHour"><option value="0">12 AM</option><option value="4">4 AM</option></select>');
  const result=await page.evaluate(({loadCode,saveCode})=>{
   const select=document.getElementById('drawerEndHour');
   new Function('s',loadCode)({schedule_end_hour:'0'});
   const payload=new Function('return ({'+saveCode+'})')();
   return {value:select.value,payload};
  },{loadCode,saveCode});
  assert.equal(result.value,'0');
  assert.equal(result.payload.schedule_end_hour,'0');
 } finally {await browser.close();}
})().catch(error=>{console.error(error);process.exitCode=1;});
'''
    result = subprocess.run(
        [node, "-e", script],
        input=json.dumps([module, executable, loader.group(0), saver.group(0)]),
        text=True, capture_output=True, timeout=30,
    )
    assert result.returncode == 0, result.stderr


def test_device_table_keeps_values_on_one_line_and_scrolls_horizontally():
    html = (ROOT / "updater/templates/monitor.html").read_text(encoding="utf-8")
    assert '<div class="u-overflow-x-auto" id="deviceTableScroll">' in html
    assert "#deviceTable th,\n        #deviceTable td {\n            white-space: nowrap;" in html
    assert "#deviceTableScroll {\n            min-width: 0;\n            overflow-x: auto;" in html
    assert re.search(r"\.tree-table\s*\{\s*width: 100%;", html)
    assert re.search(r"#deviceTable th:first-child\s*\{\s*width: 100%;", html)
    assert re.search(r"\.device-name-group\s*\{[^}]*contain: inline-size;", html)


def test_firmware_hold_help_shows_date_rules_in_real_template():
    html = (ROOT / "updater/templates/monitor.html").read_text(encoding="utf-8")
    assert re.search(
        r'<input[^>]+id="drawerCanaryHoldDays"[^>]+aria-describedby="drawerHoldHelp"',
        html,
    )
    help_text = re.search(
        r'<div class="u-text-xs-muted" id="drawerHoldHelp">([^<]+)</div>',
        html,
    )
    assert help_text, "Firmware Hold help must be visible in the template"
    assert "release date in the firmware filename" in help_text.group(1)
    assert "no release date" in help_text.group(1)
    assert "download date" in help_text.group(1)
    assert "Legacy files with no recorded download date clear the hold." in help_text.group(1)


@pytest.mark.parametrize(("state", "shape_rule"), [
    ("green", r"border-radius:\s*50%"),
    ("yellow", r"clip-path:\s*polygon\("),
    ("red", r"border-radius:\s*0"),
    ("offline", r"border-radius:\s*0"),
])
def test_aggregate_health_dots_have_distinct_shapes(state, shape_rule):
    html = (ROOT / "updater/templates/monitor.html").read_text(encoding="utf-8")
    rule = re.search(
        rf"\.row-status-dot\.{state}\s*\{{([^}}]*)\}}", html
    )
    assert rule, f"missing {state} status-dot class"
    assert re.search(shape_rule, rule.group(1)), f"{state} status-dot has no shape cue"


@pytest.mark.parametrize(("state", "shape_rule"), [
    ("green", r"border-radius:\s*50%"),
    ("yellow", r"clip-path:\s*polygon\("),
    ("red", r"border-radius:\s*0"),
    ("offline", r"border-radius:\s*0"),
])
def test_cpe_table_marks_match_chart_state_shapes(state, shape_rule):
    html = (ROOT / "updater/templates/monitor.html").read_text(encoding="utf-8")
    rule = re.search(rf"\.device-icon\.cpe\.{state}\s*\{{([^}}]*)\}}", html)
    assert rule, f"missing {state} CPE status-mark class"
    assert re.search(shape_rule, rule.group(1)), f"{state} CPE mark has no matching shape"
    cpe_health = re.search(r"const health = ([^;]+);", html)
    assert cpe_health and "parentOffline ? 'offline'" in cpe_health.group(1)


def test_cpe_table_marks_render_chart_shapes_in_chromium():
    node = shutil.which("node")
    module = os.environ.get("SIXTYOPS_UI_PLAYWRIGHT_MODULE", "playwright")
    executable = os.environ.get("SIXTYOPS_UI_CHROMIUM_EXECUTABLE")
    if not node or not executable or not Path(executable).is_file():
        pytest.skip("Node, Playwright, and cached Chromium are required")
    source = (ROOT / "updater/templates/monitor.html").read_text(encoding="utf-8")
    style = re.search(r"<style>(.*?)</style>", source, re.S).group(1)
    script = r'''
const assert=require('node:assert/strict');
const [modulePath,executablePath,style]=JSON.parse(require('node:fs').readFileSync(0,'utf8'));
(async()=>{
 const browser=await require(modulePath).chromium.launch({executablePath});
 try {
  const page=await browser.newPage();
  await page.setContent(`<style>${style}</style><div class="device-icon cpe green"></div><div class="device-icon cpe yellow"></div><div class="device-icon cpe red"></div><div class="device-icon cpe offline"></div>`);
  const shapes=await page.locator('.device-icon.cpe').evaluateAll(nodes=>nodes.map(node=>{const s=getComputedStyle(node);return {radius:s.borderRadius,clip:s.clipPath,background:s.backgroundColor,border:s.borderColor}}));
  assert.equal(shapes[0].radius,'50%');
  assert.notEqual(shapes[1].clip,'none');
  assert.equal(shapes[2].radius,'0px');
  assert.equal(shapes[3].radius,'0px');
  assert.equal(shapes[3].background,'rgba(0, 0, 0, 0)');
 } finally {await browser.close();}
})().catch(error=>{console.error(error);process.exitCode=1;});
'''
    result = subprocess.run([node, "-e", script], input=json.dumps([module, executable, style]),
                            text=True, capture_output=True, timeout=30)
    assert result.returncode == 0, result.stderr


def test_aggregate_health_dots_expose_accessible_names_in_browser():
    node = shutil.which("node")
    module = os.environ.get("SIXTYOPS_UI_PLAYWRIGHT_MODULE", "playwright")
    executable = os.environ.get("SIXTYOPS_UI_CHROMIUM_EXECUTABLE")
    if not node or not executable:
        pytest.skip("An existing Node/Playwright package and cached Chromium are required")

    source = (ROOT / "updater/templates/monitor.html").read_text(encoding="utf-8")
    dot_templates = list(re.finditer(
        r"`<span class=\"row-status-dot \$\{(apHealth|swHealth)\}\"[^`]*</span>`",
        source,
    ))
    assert len(dot_templates) == 2, "AP and switch rows must render status dots"
    assert {match.group(1) for match in dot_templates} == {"apHealth", "swHealth"}
    templates = [match.group(0) for match in dot_templates]

    script = r'''
const assert=require('node:assert/strict');
const [modulePath, executablePath, templates]=JSON.parse(require('node:fs').readFileSync(0,'utf8'));
(async()=>{
 const browser=await require(modulePath).chromium.launch({executablePath});
 try {
  const page=await browser.newPage();
  await page.setContent('<div id="rows"></div>');
  const labels={green:'Survives local storms',yellow:'Survives heavy rain',red:'May drop in heavy rain',offline:'Offline'};
  const escapeHtml=text=>String(text??'').replace(/[&<>"']/g,c=>({'&':'&amp;','<':'&lt;','>':'&gt;','"':'&quot;',"'":'&#39;'}[c]));
  for (const template of templates) {
   const health=template.includes('${apHealth}')?'apHealth':'swHealth';
   const info=health==='apHealth'?'apInfo':'swInfo';
   const render=new Function(health,info,'aggDotTitle','escapeHtml',`return ${template}`);
   const classes=[];
   for (const state of ['green','yellow','red','offline']) {
    const name=labels[state];
    const markup=render(state,{bucket:state,signalOnly:false},info=>labels[info.bucket],escapeHtml);
    await page.locator('#rows').evaluate((el,html)=>{el.innerHTML=html},markup);
    const dot=page.getByRole('img',{name,exact:true});
    assert.equal(await dot.count(),1,`missing accessible image named ${name}`);
    assert.equal(await dot.getAttribute('title'),name,`missing hover text for ${name}`);
    const className=await dot.getAttribute('class');
    assert.ok(className.includes(` ${state}`),`missing ${state} class`);
    classes.push(className);
   }
   assert.equal(new Set(classes).size,4,'status dots must have distinct state classes');
  }
 } finally {await browser.close();}
})().catch(error=>{console.error(error);process.exitCode=1;});
'''
    result = subprocess.run(
        [node, "-e", script], input=json.dumps([module, executable, templates]),
        text=True, capture_output=True, timeout=30,
    )
    assert result.returncode == 0, result.stderr


@pytest.mark.parametrize("name_call", [
    "deviceNameHtml(ap.ip, apName)",
    "deviceNameHtml(sw.ip, swName)",
    "deviceNameHtml('', site.name)",
    "deviceNameHtml(cpeIp, cpeName)",
])
def test_device_rows_put_names_in_shrinking_group(name_call):
    html = (ROOT / "updater/templates/monitor.html").read_text(encoding="utf-8")
    assert re.search(
        r'<div class="device-name-group">\s*\$\{' + re.escape(name_call) + r"\}",
        html,
    )


def test_device_name_shows_full_text_on_keyboard_focus():
    html = (ROOT / "updater/templates/monitor.html").read_text(encoding="utf-8")
    assert re.search(r"\.device-name\s*\{[^}]*text-overflow: ellipsis;", html)
    focus = re.search(r"\.device-name:focus\s*\{([^}]*)\}", html).group(1)
    assert "overflow: visible;" in focus
    assert "white-space: normal;" in focus
    assert "overflow-wrap: anywhere;" in focus
    assert '<span class="device-name" tabindex="0">${safe}</span>' in html
    assert '<span class="name-static device-name" tabindex="0" data-ip="${ip}">${safe}</span>' in html
    assert '<a href="/api/device-portal/${ip}" target="_blank" class="name-link device-name"' in html


def test_device_name_column_keeps_phone_width_and_scrolls_at_390px():
    node = shutil.which("node")
    module = os.environ.get("SIXTYOPS_UI_PLAYWRIGHT_MODULE", "playwright")
    executable = os.environ.get("SIXTYOPS_UI_CHROMIUM_EXECUTABLE")
    if not node or not executable:
        pytest.skip("An existing Node/Playwright package and cached Chromium are required")
    source = (ROOT / "updater/templates/monitor.html").read_text(encoding="utf-8")
    style = source.split("<style>", 1)[1].split("</style>", 1)[0]
    html = """<style>{}</style><div id="deviceTableScroll"><table id="deviceTable" class="tree-table">
        <thead><tr><th>Name</th><th>Model</th><th>Firmware</th><th>Status</th></tr></thead>
        <tbody><tr><td class="name-cell"><div class="device-name-group">
        <span class="device-name" tabindex="0">Tower-Alpha-Long-Site-Name</span>
        </div></td><td>Model</td><td>1.0.0</td><td>Online</td></tr></tbody>
        </table></div>""".format(style)
    script = r'''
const assert=require('node:assert/strict');
const [modulePath, executablePath, html]=JSON.parse(require('node:fs').readFileSync(0,'utf8'));
(async()=>{
 const browser=await require(modulePath).chromium.launch({executablePath});
 try {
  const page=await browser.newPage({viewport:{width:390,height:844}});
  await page.setContent(html);
  const before=await page.evaluate(()=>({
   cell:document.querySelector('.name-cell').getBoundingClientRect().width,
   scroll:document.querySelector('#deviceTableScroll').scrollWidth,
   client:document.querySelector('#deviceTableScroll').clientWidth,
   overflow:getComputedStyle(document.querySelector('.device-name')).textOverflow
  }));
  assert.ok(before.cell>=208,JSON.stringify(before));
  assert.ok(before.scroll>before.client,JSON.stringify(before));
  assert.equal(before.overflow,'ellipsis');
  const name=page.locator('.device-name'); await name.focus();
  const focused=await name.evaluate(el=>({
   overflow:getComputedStyle(el).overflow,
   whiteSpace:getComputedStyle(el).whiteSpace
  }));
  assert.equal(focused.overflow,'visible',JSON.stringify(focused));
  assert.equal(focused.whiteSpace,'normal',JSON.stringify(focused));
  assert.match(await name.textContent(),/Tower-Alpha-Long-Site-Name/);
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


@pytest.mark.parametrize(("width", "class_name"), [(80, "device-notes"), (75, "device-date")])
def test_device_table_hides_secondary_values_at_narrow_widths(width, class_name):
    html = (ROOT / "updater/templates/monitor.html").read_text(encoding="utf-8")
    assert re.search(
        rf"@media \(max-width: {width}rem\)\s*\{{\s*"
        rf"#deviceTable \.{class_name}\s*\{{\s*display: none;",
        html,
    )


def test_monitor_weather_and_bank_labels_match_behavior(authed_client):
    html = authed_client.get("/").text
    assert "sampled ${sampleTime}" in html
    assert "currently ${tempDisplay}" not in html
    assert 'id="drawerParallel"' not in html
    assert "parallel_updates:" not in html
    assert "Manual Update Bank Mode" in html
    assert "Scheduled updates use one bank." in html
    assert "Updates run one device at a time." in html


def test_monitor_page_does_not_render_pre_update_reboot_switch(authed_client):
    html = authed_client.get("/").text
    assert "Pre-update Reboot" not in html
    assert "drawerPreRebootToggle" not in html
    assert "toggleDrawerPreReboot" not in html
    assert "Each device reboots before its firmware update." in html


def test_monitor_static_references_resolve(authed_client):
    html = authed_client.get("/").text
    refs = set(STATIC_REF.findall(html))
    assert refs, "monitor page lists no static assets"
    for ref in sorted(refs):
        response = authed_client.get(ref)
        assert response.status_code == 200, f"{ref} returned {response.status_code}"


def test_login_page_renders(client):
    response = client.get("/login")
    assert response.status_code == 200
    assert 'name="username"' in response.text
    assert 'name="password"' in response.text
    for marker in TEMPLATE_ERROR_MARKERS[:3]:
        assert marker not in response.text


def test_unauthenticated_monitor_page_does_not_render(client):
    response = client.get("/", follow_redirects=False)
    assert response.status_code in (302, 303, 307, 401)


def test_updates_bar_has_one_save_cluster_and_full_notice(authed_client):
    html = authed_client.get('/').text
    assert html.count('id="drawerSaveBtn"') == 1
    assert 'class="bar-save-cluster hidden"' in html
    assert 'aria-describedby="barNotice"' in html
    assert 'id="barNotice" role="status"' in html
    assert 'onclick="openFirmwareStopResolution()">Resolve stop</button>' in html
    for removed in ('drawerSaveRow', 'drawerUnsavedDot', 'barBlockReason', 'barDeviceCountSection', 'barBehindCount'):
        assert f'id="{removed}"' not in html
    for element in ('barQueueRemaining', 'barQueueNextWindow'):
        assert html.count(f'id="{element}"') == 1
    css = re.search(r'\.status-bar-notice \{(.*?)\}', html, re.S)[1]
    assert 'white-space: normal' in css
    assert 'text-overflow' not in css
    assert 'max-width' not in css
