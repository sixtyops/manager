"""Exercise the embedded SvelteKit console with Chromium and axe-core."""

from __future__ import annotations

import os
import re
from pathlib import Path

import pytest

playwright_sync = pytest.importorskip("playwright.sync_api")
axe_mod = pytest.importorskip("axe_playwright_python.sync_playwright")

sync_playwright = playwright_sync.sync_playwright
Axe = axe_mod.Axe

VIEWPORTS = [(1440, 900), (1280, 800), (890, 626), (466, 678)]
BROWSER_SIZES = [pytest.param((w, h), id=f"{w}-{h}") for w, h in VIEWPORTS]

WCAG_AA_OPTIONS = {
    "runOnly": {
        "type": "tag",
        "values": ["wcag2a", "wcag2aa", "wcag21a", "wcag21aa", "wcag22aa"],
    }
}


def _find_chromium_executable() -> str | None:
    """Use an already-cached Chromium binary if Playwright's pinned version differs locally."""
    explicit = os.environ.get("PLAYWRIGHT_CHROMIUM_EXECUTABLE")
    if explicit and Path(explicit).is_file():
        return explicit
    return None


def _launch_browser(p):
    executable = _find_chromium_executable()
    if executable:
        return p.chromium.launch(headless=True, executable_path=executable)
    try:
        return p.chromium.launch(headless=True)
    except Exception:
        # Fallback to any cached Playwright headless shell on developer hosts.
        cache_roots = (
            Path.home() / "Library" / "Caches" / "ms-playwright",
            Path.home() / ".cache" / "ms-playwright",
        )
        for root in cache_roots:
            if not root.is_dir():
                continue
            for candidate in sorted(root.glob("chromium*/**/chrome-headless-shell*"), reverse=True):
                if candidate.is_file() and os.access(candidate, os.X_OK):
                    return p.chromium.launch(headless=True, executable_path=str(candidate))
            for candidate in sorted(root.glob("chromium*/**/Chromium"), reverse=True):
                if candidate.is_file() and os.access(candidate, os.X_OK):
                    return p.chromium.launch(headless=True, executable_path=str(candidate))
        raise


@pytest.fixture(scope="session")
def chromium_browser():
    with sync_playwright() as playwright:
        browser = _launch_browser(playwright)
        try:
            yield browser
        finally:
            browser.close()


def _assert_axe_clean(page, label: str) -> None:
    results = Axe().run(page, options=WCAG_AA_OPTIONS)
    violations = results.response.get("violations", [])
    if violations:
        summary = [
            f"{v['id']} ({v.get('impact')}): {v.get('help')} -> "
            f"{[n.get('target') for n in v.get('nodes', [])[:3]]}"
            for v in violations
        ]
        pytest.fail(f"WCAG 2.2 AA violation(s) on {label}:\n" + "\n".join(summary))


@pytest.mark.known_bug(
    reason="Python v1 does not serve the SvelteKit console.",
    issue="https://github.com/sixtyops/manager/issues/1499",
)
@pytest.mark.parametrize("width,height", VIEWPORTS)
def test_console(manager, admin_client, width, height, chromium_browser):
    from playwright.sync_api import expect

    from acceptance.test_inventory import verify_inventory_recovery

    with manager.client() as guest:
        assert guest.get("/", follow_redirects=False).headers["location"] == "/login"
    verify_inventory_recovery(admin_client)
    if width == 466:
        assert admin_client.put("/api/settings", json={"timezone": "auto"}).status_code == 200
    site = admin_client.post("/api/sites", json={"name": "North ridge"})
    assert site.status_code == 200
    fields = {
        "site_id": site.json()["id"], "vendor": "tachyon", "model": "TNA-301",
        "username": "test", "password": "synthetic-device-password",
    }
    parent = admin_client.post("/api/devices", json={**fields, "ip": "192.0.2.31", "role": "ap"})
    assert parent.status_code == 200
    assert admin_client.post("/api/devices", json={
        **fields, "ip": "192.0.2.32", "role": "cpe", "parent_device_id": parent.json()["id"],
    }).status_code == 200
    assert admin_client.post("/api/standards", json={
        "scope": {"level": "global", "id": "all"}, "fields": {"ntp": "time.example"},
    }).status_code == 201
    shell = admin_client.get("/")
    assert shell.status_code == 200
    assert "unsafe-inline" not in shell.headers["content-security-policy"]
    assert '<script src="/static/start.js">' in shell.text
    assert admin_client.get("/static/missing.js").status_code == 404
    scheme = "dark" if width in (466, 1280) else "light"
    context = chromium_browser.new_context(
        color_scheme=scheme,
        viewport={"width": width, "height": height}, timezone_id="America/Chicago",
    )
    try:
        context.add_cookies([{
            "name": "session_id",
            "value": admin_client.cookies["session_id"],
            "url": manager.url,
        }])
        page = context.new_page()
        page.set_default_timeout(5000)
        errors = []
        page.on("pageerror", lambda error: errors.append(str(error)))
        page.on("console", lambda msg: errors.append(msg.text) if msg.type == "error" else None)
        page.on("response", lambda res: errors.append(res.url) if res.status >= 400 else None)
        page.add_init_script("""
            window.policyErrors = [];
            document.addEventListener("securitypolicyviolation", e => policyErrors.push(e.violatedDirective));
        """)
        page.goto(f"{manager.url}/next", wait_until="networkidle")
        expect(page).to_have_url(f"{manager.url}/")
        assert not errors, errors
        main = page.get_by_role("main")
        nav = page.get_by_role("navigation", name="Main")

        def click(name, root=main):
            root.get_by_role("button", name=name, exact=True).click()

        def check(label):
            assert page.evaluate("getComputedStyle(document.documentElement).colorScheme") == scheme
            title = {"Firmware": "Versions", "Backups": "Configuration backups", "Enabled schedule": "Overview", "Nightly rollout preview": "Options"}.get(label, label)
            expect(main.get_by_role("heading", level=1)).to_have_text(title)
            expect(main.get_by_role("status")).to_have_count(0)
            expect(main.get_by_role("alert")).to_have_count(0)
            assert page.evaluate("document.documentElement.scrollWidth <= innerWidth"), label
            assert not page.evaluate("window.policyErrors"), label
            assert not errors, errors
            assert not page.locator('a[href^="/#"],a[href^="/next"]').count()
            _assert_axe_clean(page, label)
            if output := os.environ.get("MANAGER_UI_SCREENSHOT_DIR"):
                Path(output).mkdir(parents=True, exist_ok=True)
                name = label.lower().replace(" ", "-")
                page.screenshot(path=str(Path(output) / f"console-{width}-{name}.png"), full_page=True)

        expect(main.get_by_text("Schedule off")).to_be_visible()
        check("Overview")
        click("Global Stop", page)
        page.keyboard.press("Escape")
        assert admin_client.get("/api/config/stop").json()["stopped"] is False
        for toggle, confirm, stopped in (
            ("Global Stop", "Activate Global Stop", True),
            ("Resume operations", "Resume operations", False),
        ):
            click(toggle, page)
            dialog = page.get_by_role("dialog")
            dialog.get_by_label("Reason").fill("Browser test")
            click(confirm, dialog)
            expect(dialog).not_to_be_visible()
            assert admin_client.get("/api/config/stop").json()["stopped"] is stopped
        expect(main.get_by_role("button", name="Review plan")).to_have_count(0)
        expect(main.get_by_role("region", name="Activity")).to_have_count(0)
        main.get_by_role("button", name="Config drift").click()
        check("Config drift")
        expect(nav.get_by_role("button", name="Config")).to_have_attribute("aria-current", "page")
        page.emulate_media(reduced_motion="reduce")
        nav.get_by_role("button", name="Firmware").press("Enter")
        expect(nav.get_by_role("button", name="Firmware")).to_have_attribute("aria-current", "page")
        expect(nav.locator("canvas")).to_be_hidden()
        assert nav.evaluate("element => element.getAnimations({subtree: true}).length") == 0
        page.emulate_media(reduced_motion="no-preference")
        main.get_by_role("button", name="Review plan").click()
        check("Plan review")
        click("Overview", nav)
        for label in ("Fleet", "Config", "Firmware"):
            click(label, nav)
            check(label)
            if label == "Fleet":
                _button(main, "Filters").click()
                main.get_by_role("combobox", name="Site").select_option(label=_site_label(main, "North ridge"))
                expect(main.get_by_role("link", name="192.0.2.31")).to_be_visible()
                expect(main.get_by_role("link", name="192.0.2.32")).to_have_attribute("href", "https://192.0.2.32/")
                check(label)
            if label == "Config":
                main.get_by_role("button", name="Unknown", exact=True).click()
                main.get_by_role("button", name="ntp 192.0.2.31").click()
                expect(main.get_by_text("Effective · all")).to_be_visible()
                check(label)
        for label in ("Progress", "Options"):
            click(label)
            check(label)
        expect(main.get_by_label("Firmware Hold (days)")).to_be_visible()
        zone = main.get_by_role("combobox", name="Time zone", exact=True)
        switch = main.get_by_role("switch", name="Scheduled firmware updates")
        expect(zone).to_have_value("America/Chicago")
        expect(switch).not_to_be_checked()
        expect(main.get_by_role("button", name="Review changes")).to_be_disabled()
        start_hour = _button(main, "Start Set hour")
        start_hour.click()
        picker = page.get_by_role("dialog", name="Start time")
        wheel = picker.get_by_role("listbox", name="Hour")
        expect(wheel).to_be_focused()
        expect(picker.get_by_text("12:00 AM", exact=True)).to_be_visible()
        click("PM", picker)
        expect(picker.get_by_text("12:00 PM", exact=True)).to_be_visible()
        _check(page, "Hour picker")
        # Global Stop stays interactive while the hour picker is open.
        page.get_by_role("button", name="Global Stop", exact=True).click()
        stop = page.get_by_role("dialog", name="Activate Global Stop?")
        expect(stop).to_be_visible()
        click("Cancel", stop)
        expect(stop).not_to_be_visible()
        expect(picker).to_be_visible()
        wheel.focus()
        page.keyboard.press("Escape")
        expect(start_hour).to_be_focused()
        expect(main.get_by_role("button", name="Review changes")).to_be_disabled()
        start_hour.click()
        wheel.press("ArrowDown")
        wheel.press("ArrowDown")
        wheel.press("Enter")
        expect(_button(main, "Start 2:00 AM")).to_be_visible()
        click("End Set hour")
        picker = page.get_by_role("dialog", name="End time")
        picker.get_by_role("option", name="5:00", exact=True).click()
        click("PM", picker)
        click("Done", picker)
        expect(_button(main, "End 5:00 PM")).to_be_visible()
        expect(main.get_by_text("15 hours local time")).to_be_visible()
        click("Start 2:00 AM")
        click("PM", dialog)
        dialog.get_by_role("listbox").press("End")
        click("Done", dialog)
        expect(main.get_by_text("18 hours local time · Ends next day")).to_be_visible()
        click("Start 11:00 PM")
        click("AM", dialog)
        dialog.get_by_role("option", name="2:00", exact=True).click()
        click("Done", dialog)
        click("Tue")
        switch.press("Space")
        expect(switch).to_be_checked()
        check("Options")
        click("Review changes")
        expect(dialog.get_by_text("Time zone · America/Chicago")).to_be_visible()
        click("Cancel", dialog)
        before = admin_client.get("/api/settings").json()["settings"]
        assert before.get("timezone") in (None, "", "auto")
        assert before.get("schedule_enabled") != "true"
        click("Review changes")
        expect(page.get_by_role("dialog")).to_contain_text("5:00 PM")
        click("Save changes", page.get_by_role("dialog"))
        expect(page.get_by_role("dialog")).not_to_be_visible()
        saved = admin_client.get("/api/settings").json()["settings"]
        assert saved["timezone"] == "America/Chicago"
        assert saved["schedule_enabled"] == "true"
        assert saved["schedule_days"] == "tue"
        assert saved["schedule_start_hour"] == "2"
        assert saved["schedule_end_hour"] == "17"
        click("Overview", nav)
        expect(main.get_by_text("2:00 AM → 5:00 PM")).to_be_visible()
        expect(main.get_by_text("Last start before 4:45 PM")).to_be_visible()
        expect(main.get_by_role("slider", name="Pace")).to_have_count(0)
        check("Enabled schedule")
        click("Firmware", nav)
        click("Options")
        bars = main.get_by_role("list", name="Estimated radios per night").locator("b")
        expect(bars).to_have_text(["1", "2", "5", "15", "50", "127"])
        patterns = main.get_by_role("group", name="Rollout pattern")
        for label in ("Exponential", "Linear", "All in window"):
            expect(_button(patterns, label).locator("svg[aria-hidden=true] path[d]")).to_be_visible()
        click("All in window")
        expect(bars).to_have_text(["200"])
        click("Linear")
        expect(bars).to_have_text(["5"] * 7)
        check("Nightly rollout preview")
        click("Review changes")
        expect(dialog.get_by_text("Rollout curve · Linear")).to_be_visible()
        click("Save changes", dialog)
        expect(dialog).not_to_be_visible()
        expect(main.get_by_role("button", name="Linear")).to_have_attribute("aria-pressed", "true")
        assert admin_client.get("/api/settings").json()["settings"]["firmware_rollout_curve"] == "linear"
        click("Overview", nav)
        expect(main.get_by_text("Last start before 4:45 PM")).to_be_visible()
        click("Firmware", nav)
        click("Options")
        zone.select_option("Europe/Paris")
        click("Review changes")
        expect(dialog.get_by_text("Time zone · Europe/Paris")).to_be_visible()
        click("Save changes", dialog)
        expect(dialog).not_to_be_visible()
        page.reload(wait_until="networkidle")
        expect(zone).to_have_value("Europe/Paris")
        expect(switch).to_be_checked()
        expect(main.get_by_role("button", name="Review changes")).to_be_disabled()
        assert admin_client.get("/api/settings").json()["settings"]["timezone"] == "Europe/Paris"
        click("Wed")
        click("Review changes")
        assert admin_client.put("/api/settings", json={"timezone": "UTC"}).status_code == 200
        click("Save changes", dialog)
        expect(dialog.get_by_role("alert")).to_contain_text("Settings changed")
        click("Cancel", dialog)
        current = admin_client.get("/api/settings").json()["settings"]
        assert current["timezone"] == "UTC"
        assert current["schedule_days"] == "tue"
        click("More", nav)
        check("More")
        for label in ("Activity history", "Backups", "Arming keys", "Users", "System settings"):
            main.get_by_role("button", name=label).click()
            check(label)
            click("More", nav)
        assert not errors, errors
    finally:
        context.close()


@pytest.mark.known_bug(
    reason="Python v1 does not serve the SvelteKit console.",
    issue="https://github.com/sixtyops/manager/issues/1499",
)
@pytest.mark.parametrize("role", ["viewer", "operator"])
def test_console_non_admin(manager, admin_client, admin_password, role, chromium_browser):
    from playwright.sync_api import expect

    from acceptance.auth import login
    from acceptance.test_inventory import verify_inventory_recovery

    verify_inventory_recovery(admin_client)
    site = admin_client.post("/api/sites", json={"name": "North ridge"}).json()["id"]
    assert admin_client.post("/api/devices", json={
        "site_id": site, "ip": "192.0.2.31", "model": "TNA-301", "vendor": "tachyon",
        "role": "ap", "username": "test", "password": "synthetic-device-password",
    }).status_code == 200
    assert admin_client.post("/api/users", json={
        "username": role, "password": admin_password, "role": role,
    }).status_code == 200
    with manager.client() as client:
        login(client, role, admin_password)
        assert client.get("/api/firmware/live").status_code == 403
        context = chromium_browser.new_context()
        try:
            context.add_cookies([{
                "name": "session_id",
                "value": client.cookies["session_id"],
                "url": manager.url,
            }])
            page = context.new_page()
            errors = []
            page.on("response", lambda res: errors.append(res.url) if res.status >= 400 else None)
            page.on("pageerror", lambda error: errors.append(str(error)))
            page.goto(f"{manager.url}/next/", wait_until="networkidle")
            expect(page.get_by_text("Stop clear")).to_be_visible()
            expect(page.get_by_role("button", name="Global Stop")).to_have_count(0)
            expect(page.get_by_role("button", name="Firmware activity")).to_have_count(0)
            nav = page.get_by_role("navigation", name="Main")
            _button(nav, "Fleet").click()
            _button(page, "Filters").click()
            expect(_button(page, "Out of date")).to_be_disabled()
            expect(page.get_by_text("Target unavailable")).to_be_visible()
            _button(page, "Details for 192.0.2.31").click()
            dialog = page.get_by_role("dialog")
            expect(dialog).to_be_visible()
            expect(_button(dialog, "Remove radio")).to_have_count(int(role == "operator"))
            expect(dialog.get_by_label("Radio password")).to_have_count(int(role == "operator"))
            _check(page, role + " radio details")
            page.keyboard.press("Escape")
            expect(dialog).not_to_be_visible()
            nav.get_by_role("button", name="Firmware").click()
            expect(page.get_by_text("An administrator can review", exact=False)).to_be_visible()
            page.get_by_role("button", name="Options").click()
            expect(page.get_by_role("switch", name="Scheduled firmware updates")).to_be_disabled()
            expect(page.get_by_role("combobox", name="Time zone")).to_be_disabled()
            expect(page.locator(".hour-field")).to_have_count(2)
            for field in page.locator(".hour-field").all():
                expect(field).to_be_disabled()
            expect(page.get_by_role("button", name="Review changes")).to_have_count(0)
            nav.get_by_role("button", name="More").click()
            expect(page.get_by_role("button", name="System settings")).to_be_visible()
            expect(page.get_by_role("button", name="Arming keys")).to_have_count(0)
            page.get_by_role("button", name="Sign out").click()
            expect(page).to_have_url(f"{manager.url}/login")
            assert not errors, errors
        finally:
            context.close()


@pytest.fixture
def manager(target, request):
    from dataclasses import replace

    # Chromium requires a domain name for WebAuthn. Keep the listener on loopback.
    dev_bench = request.node.originalname == "test_first_update"
    with replace(target, public_host="localhost", allow_dev_bench_key=dev_bench).start() as running:
        yield running


@pytest.fixture
def expected_conflicts():
    return set()


@pytest.fixture
def console_page(request, manager, chromium_browser, expected_conflicts):
    width, height = request.param
    context = chromium_browser.new_context(viewport={"width": width, "height": height})
    try:
        page = context.new_page()
        page.set_default_timeout(6500)
        errors = []

        def console_error(msg):
            if msg.type != "error":
                return
            if msg.location["url"] in expected_conflicts and "409" in msg.text:
                return
            errors.append(msg.text)

        def response_error(res):
            if res.status >= 400 and not (res.status == 409 and res.url in expected_conflicts):
                errors.append(res.url)

        page.on("pageerror", lambda error: errors.append(str(error)))
        page.on("console", console_error)
        page.on("response", response_error)
        yield page
        assert not errors, errors
    finally:
        context.close()


def _site_label(page, name):
    return page.get_by_role("combobox", name="Site").locator("option", has_text=name).inner_text()


def _button(page, name):
    return page.get_by_role("button", name=name, exact=True)


@pytest.mark.parametrize("console_page", [(375, 812)], indirect=True)
@pytest.mark.parametrize("renderer", ["webgl", "software", "unavailable"])
@pytest.mark.parametrize("scheme", ["light", "dark"])
def test_navigation_lens(manager, admin_client, console_page, renderer, scheme):
    from playwright.sync_api import expect

    page = console_page
    page.context.add_cookies([{
        "name": "session_id", "value": admin_client.cookies["session_id"], "url": manager.url,
    }])
    page.goto(manager.url + "/#more")
    nav = page.get_by_role("navigation", name="Main")
    expect(_button(nav, "More")).to_have_attribute("aria-current", "page")
    page.evaluate("""renderer => {
        const getContext = HTMLCanvasElement.prototype.getContext;
        HTMLCanvasElement.prototype.getContext = function(kind, options) {
            if (kind !== 'webgl2') return getContext.call(this, kind, options);
            document.querySelector('nav').dataset.pressed = 'true';
            window.gl = renderer === 'unavailable' ? null : getContext.call(this, kind, options);
            if (window.gl) {
                const extension = gl.getExtension.bind(gl);
                const parameter = gl.getParameter.bind(gl);
                gl.getExtension = name => {
                    if (name !== 'WEBGL_debug_renderer_info') return extension(name);
                    return renderer === 'software' ? { UNMASKED_RENDERER_WEBGL: -1 } : null;
                };
                gl.getParameter = key => key === -1 ? 'SwiftShader' : parameter(key);
            }
            return window.gl;
        };
        const nav = document.querySelector('nav');
        new MutationObserver(() => {
            nav.dataset.drewLens = 'true';
        }).observe(nav, {attributes: true, attributeFilter: ['data-glass']});
    }""", renderer)
    fleet = _button(nav, "Fleet")
    more = _button(nav, "More")
    page.emulate_media(color_scheme=scheme)
    if scheme == "dark":
        assert more.evaluate(r"""button => {
            const rgb = value => value.match(/\d+/g).slice(0, 3).map(Number);
            const pill = getComputedStyle(button.querySelector('.nav-lens')).backgroundColor;
            const ink = getComputedStyle(button).color;
            return rgb(pill).every(c => c > 200) && rgb(ink).every(c => c < 40);
        }""")
    more.hover(position={"x": 12, "y": 20})
    page.wait_for_function("""() => {
        const active = document.querySelector('nav button[aria-current]');
        return getComputedStyle(active, '::after').opacity === '1';
    }""")
    assert "radial-gradient" in more.evaluate("button => getComputedStyle(button, '::after').backgroundImage")
    gloss = "button => getComputedStyle(button, '::after').backgroundPositionX"
    left = more.evaluate(gloss)
    more.hover(position={"x": 40, "y": 20})
    assert more.evaluate(gloss) != left
    expect(nav.locator("canvas")).to_be_hidden()
    fleet.hover()
    page.mouse.down()
    expect(nav).to_have_attribute("data-pressed", "true")
    shader = renderer == "webgl" and page.evaluate("!!window.gl")
    if shader:
        expect(nav.locator("canvas")).to_be_visible(timeout=10000)
    expect(more).to_have_attribute("aria-current", "page")
    page.keyboard.press("Escape")
    page.mouse.up()
    expect(nav.locator("canvas")).to_be_hidden()
    expect(more).to_have_attribute("aria-current", "page")

    more.hover()
    page.mouse.down()
    nav.evaluate("""nav => {
        const canvas = nav.querySelector('canvas');
        window.dragError = new Promise(resolve => {
            window.addEventListener('pointermove', event => {
                requestAnimationFrame(() => {
                    if (!nav.hasAttribute('data-glass')) {
                        const lens = nav.querySelector('.nav-lens').getBoundingClientRect();
                        resolve(Math.abs(lens.left + lens.width / 2 - event.clientX));
                        return;
                    }
                    const box = canvas.getBoundingClientRect();
                    const y = nav.getBoundingClientRect().top + nav.offsetHeight / 2;
                    const row = Math.round((y - box.top) * canvas.height / box.height);
                    const pixels = canvas.getContext('2d').getImageData(0, row, canvas.width, 1).data;
                    const solid = [];
                    for (let x = 0; x < canvas.width; x++) {
                        if (pixels[x * 4 + 3] > 200) solid.push(x);
                    }
                    const center = (solid[0] + solid.at(-1) + 1) / 2;
                    const screenX = box.left + center * box.width / canvas.width;
                    resolve(Math.abs(screenX - event.clientX));
                });
            }, {once: true});
        });
    }""")
    middle = _button(nav, "Firmware").bounding_box()
    page.mouse.move(middle["x"] + middle["width"] / 2, middle["y"] + middle["height"] / 2)
    assert page.evaluate("window.dragError") < 2
    box = fleet.bounding_box()
    page.mouse.move(box["x"] + box["width"] / 2, box["y"] + box["height"] / 2, steps=4)
    expect(more).to_have_attribute("aria-current", "page")
    page.mouse.up()
    expect(fleet).to_have_attribute("aria-current", "page")
    _button(nav, "Firmware").click()
    bar = page.get_by_role("group", name="Firmware", exact=True)
    expect(bar.get_by_role("button")).to_have_text(["Versions", "Options", "Progress"])
    versions = _button(bar, "Versions")
    timing = _button(bar, "Options")
    expect(versions).to_have_attribute("aria-current", "page")
    versions.hover()
    page.mouse.down()
    if shader:
        expect(bar.locator("canvas")).to_be_visible(timeout=10000)
    target = timing.bounding_box()
    page.mouse.move(target["x"] + target["width"] / 2, target["y"] + target["height"] / 2, steps=4)
    expect(versions).to_have_attribute("aria-current", "page")
    page.mouse.up()
    expect(timing).to_have_attribute("aria-current", "page")
    expect(_button(nav, "Firmware")).to_have_attribute("aria-current", "page")
    assert page.evaluate("window.gl !== undefined")
    if shader:
        expect(nav).to_have_attribute("data-drew-lens", "true", timeout=10000)
        assert page.evaluate("window.gl.getError()") == 0
        page.evaluate("window.gl.getExtension('WEBGL_lose_context')?.loseContext()")
    else:
        assert nav.get_attribute("data-drew-lens") is None
    expect(nav.locator("canvas")).to_be_hidden()
    _button(nav, "More").click()
    expect(_button(nav, "More")).to_have_attribute("aria-current", "page")
    expect(nav.locator(".nav-lens")).to_be_visible()
    _check(page, "Navigation")
    page.emulate_media(reduced_motion="reduce", color_scheme="dark")
    _button(nav, "Config").click()
    filters = page.get_by_role("group", name="Compliance status")
    _button(filters, "Unknown").press("Space")
    expect(_button(filters, "Unknown")).to_have_attribute("aria-pressed", "true")
    expect(filters.locator("canvas")).to_be_hidden()
    for group, label in ((filters, "Unknown"), (nav, "Config")):
        active = _button(group, label)
        page.mouse.move(0, 0)
        color = active.evaluate("button => getComputedStyle(button).color")
        active.hover()
        expect(active).to_have_css("color", color)
    _check(page, "Compliance filters")


def _check(page, label):
    assert not page.locator('a[href^="/#"],a[href^="/next"]').count()
    assert page.evaluate("document.documentElement.scrollWidth <= innerWidth"), label
    _assert_axe_clean(page, label)


def _virtual_authenticator(page, manager, key):
    import base64
    from urllib.parse import urlparse

    from cryptography.hazmat.primitives import serialization

    cdp = page.context.new_cdp_session(page)
    cdp.send("WebAuthn.enable")
    authenticator = cdp.send("WebAuthn.addVirtualAuthenticator", {"options": {
        "protocol": "ctap2", "transport": "usb", "hasResidentKey": True,
        "hasUserVerification": True, "isUserVerified": True, "automaticPresenceSimulation": True,
    }})["authenticatorId"]
    der = key.private_key.private_bytes(
        serialization.Encoding.DER, serialization.PrivateFormat.PKCS8, serialization.NoEncryption(),
    )
    cdp.send("WebAuthn.addCredential", {"authenticatorId": authenticator, "credential": {
        "credentialId": base64.b64encode(key.credential_id).decode(),
        "privateKey": base64.b64encode(der).decode(),
        "rpId": urlparse(manager.url).hostname, "signCount": 0, "isResidentCredential": False,
    }})
    return cdp, authenticator


@pytest.mark.known_bug(
    reason="Python v1 does not serve the SvelteKit console.",
    issue="https://github.com/sixtyops/manager/issues/1499",
)
@pytest.mark.parametrize("console_page", BROWSER_SIZES, indirect=True)
def test_first_update(manager, admin_client, console_page, expected_conflicts):
    import base64
    import hashlib
    import re
    import sqlite3
    from datetime import UTC, datetime

    from playwright.sync_api import expect

    from acceptance.safety.arming import _register_key
    from acceptance.test_inventory import verify_inventory_recovery

    verify_inventory_recovery(admin_client)
    site = admin_client.post("/api/sites", json={"name": "North ridge"}).json()["id"]
    device = admin_client.post("/api/devices", json={
        "site_id": site, "ip": "192.0.2.31", "model": "TNA-301", "vendor": "tachyon",
        "role": "ap", "username": "test", "password": "synthetic-device-password",
    }).json()["id"]
    hour = (datetime.now(UTC).hour + 2) % 24
    assert admin_client.put("/api/settings", json={
        "schedule_enabled": "true", "timezone": "UTC", "schedule_days": "mon,tue,wed,thu,fri,sat,sun",
        "schedule_start_hour": str(hour), "schedule_end_hour": str((hour + 3) % 24),
    }).status_code == 200
    page = console_page
    page.emulate_media(color_scheme="dark" if page.viewport_size["width"] in (1280, 466) else "light")
    page.context.add_cookies([{
        "name": "session_id", "value": admin_client.cookies["session_id"], "url": manager.url,
    }])
    with sqlite3.connect(manager.db_path) as db:
        db.execute("UPDATE devices SET pending_fingerprint=zeroblob(32), pin_transport='tls' WHERE id=?", (device,))
    hardware = _register_key(admin_client, manager.url)
    cdp, authenticator = _virtual_authenticator(page, manager, hardware)
    page.route("**/api/weather/status", lambda route: route.fulfill(json={"status": "ok"}))
    page.goto(manager.url)
    dialog = page.get_by_role("dialog")
    activity = page.get_by_role("button", name="Firmware activity")
    expect(activity).to_have_accessible_name("Firmware activity · idle")
    assert min(activity.bounding_box()[key] for key in ("width", "height")) >= 44
    activity.click()
    expect(dialog.get_by_text("No active rollout.")).to_be_visible()
    expect(dialog.get_by_text("Weather Guard ok")).to_be_visible()
    expect(dialog.get_by_text("Global Stop off")).to_be_visible()
    _check(page, "Idle activity")
    page.keyboard.press("Escape")
    expect(activity).to_be_focused()
    _button(page, "Fleet").click()
    page.evaluate("""() => {
      window.pinClicks = 0;
      document.addEventListener("click", () => window.pinClicks++, {capture:true});
    }""")
    pin = _button(page, "Trust TLS pin for 192.0.2.31")
    pin.click()
    expect(dialog).to_contain_text("192.0.2.31 · TLS port 443")
    expect(dialog).to_contain_text("00" * 32)
    _check(page, "Review pending TLS pin")
    _button(dialog, "Trust radio").click()
    expect(dialog).not_to_be_visible()
    expect(pin).to_have_count(0)
    assert page.evaluate("window.pinClicks") == 2
    with sqlite3.connect(manager.db_path) as db:
        assert db.execute("SELECT pending_fingerprint, pinned_fingerprint FROM devices WHERE id=?", (device,)).fetchone() == (None, bytes(32))
    _button(page, "More").click()
    page.get_by_role("button", name="Arming keys").click()
    expect(page.get_by_text("Acceptance test key · Hardware key")).to_be_visible()
    page.evaluate("""() => {
        const create = navigator.credentials.create.bind(navigator.credentials);
        navigator.credentials.create = ({publicKey}) => {
            window.creationPolicy = [publicKey.attestation, publicKey.authenticatorSelection.authenticatorAttachment];
            if (publicKey.attestation === "direct") throw Error("Hardware prompt cancelled");
            return create({publicKey});
        };
    }""")
    _button(page, "Register hardware key").click()
    expect(page.get_by_text("Hardware prompt cancelled")).to_be_visible()
    assert page.evaluate("window.creationPolicy") == ["direct", "cross-platform"]
    page.get_by_label("Require hardware key").click()
    _button(dialog, "Allow passkeys").click()
    expect(_button(page, "Register key or passkey")).to_be_visible()
    page.get_by_label("Key name").fill("Browser")
    _button(page, "Register key or passkey").click()
    expect(page.get_by_text("Browser · Passkey")).to_be_visible()
    assert page.evaluate("window.creationPolicy") == ["none", None]
    _check(page, "Key policy and registration")
    credential = cdp.send("WebAuthn.getCredentials", {"authenticatorId": authenticator})["credentials"]
    hardware_id = base64.b64encode(hardware.credential_id).decode()
    saved = next(c for c in credential if c["credentialId"] == hardware_id)
    cdp.send("WebAuthn.removeCredential", {
        "authenticatorId": authenticator,
        "credentialId": hardware_id,
    })
    _button(page, "Firmware").click()
    with sqlite3.connect(manager.db_path) as db:
        db.execute(
            "UPDATE devices SET firmware_version='1.16.0.1', verified_serial='synthetic', "
            "pinned_fingerprint=zeroblob(32) WHERE id=?", (device,),
        )
    image = b"synthetic test firmware"
    digest = hashlib.sha256(image).hexdigest()
    transfer = page.evaluate_handle("""([data, name]) => {
        const transfer = new DataTransfer();
        transfer.items.add(new File([data], name, {type:"application/octet-stream"}));
        return transfer;
    }""", [image.decode(), "tna-30x-v1.15.1-r55177-20000101-sysupgrade.bin"])
    page.locator("label.drop").dispatch_event("drop", {"dataTransfer": transfer})
    _button(page, "Upload firmware").click()
    expect(page.get_by_text("Uploaded and verified", exact=False)).to_be_visible()
    _button(page, "Review downgrade").click()
    _button(dialog, "Approve downgrade").click()
    expect(_button(page, "Manual rollout · 192.0.2.31")).to_be_enabled()
    with sqlite3.connect(manager.db_path) as db:
        db.execute(
            "INSERT INTO firmware_releases(vendor,family,version,channel,checksum,sha256) "
            "VALUES('tachyon','tna-30x','1.15.1.55177','stable',?,?)", (digest, digest),
        )
    page.reload()
    _button(page, "Firmware").click()
    cadence = page.get_by_role("combobox", name="Cadence for Tachyon TNA-30x")
    expect(cadence).to_have_value("0")
    cadence.select_option("90")
    _button(dialog, "Save cadence").click()
    expect(cadence).to_have_value("90")
    page.get_by_role("combobox", name="Target version for Tachyon TNA-30x").select_option("1.15.1.55177")
    security = "Security update (bypass cadence)"
    dialog.get_by_role("checkbox", name=security).check()
    _check(page, "Confirm downgrade")
    _button(dialog, "Confirm downgrade").click()
    expect(page.get_by_text("Downgrade confirmed")).to_be_visible()
    bypass = page.get_by_role("checkbox", name=security)
    expect(bypass).to_be_checked()
    expect(cadence).to_have_value("90")
    bypass.click()
    _button(dialog, "Apply cadence").click()
    expect(bypass).not_to_be_checked()
    expect(cadence).to_have_value("90")
    arm = page.get_by_role("button", name=re.compile(r"^Arm — starts (today|tomorrow) [0-9]+:[0-9]+ [AP]M$"))
    expect(arm).to_be_visible()
    # A legacy 30-minute ramp must not push a late start into tomorrow.
    current_hour = datetime.now(UTC).hour
    def retime(start_hour):
        assert admin_client.put("/api/settings", json={
            "schedule_start_hour": str(start_hour % 24),
            "schedule_end_hour": str((start_hour + 4) % 24),
        }).status_code == 200
        _button(page, "Refresh plan").click()
    retime(current_hour - 1)
    expect(_button(page, "Arm — starts now")).to_be_visible()
    retime(hour)
    arm.click()
    expect(dialog.get_by_text("Plan digest", exact=False)).to_be_visible()
    _check(page, "Review plan and window")
    _button(dialog, "Verify and arm").click()
    expect(page.get_by_role("heading", name="Armed — starts")).to_be_visible()
    expect(page.get_by_text("Grant expires", exact=False).first).to_be_visible()
    assert len(admin_client.get("/api/arming/grants").json()) == 1
    _button(page, "Overview").click()
    work = page.get_by_role("dialog", name="Firmware activity")
    expect(activity).to_have_accessible_name("Firmware activity · queued")
    expect(work).to_be_hidden()
    activity.click()
    expect(work.get_by_role("heading", name="Armed — starts")).to_be_visible()
    expect(work.get_by_text("1 radio")).to_be_visible()
    _button(work, "Close activity").click()
    chart = page.get_by_role("region", name="Fleet on desired version")
    expect(chart.get_by_text("0 of 1 device on target", exact=True)).to_be_visible()
    expect(chart.locator("svg text").filter(has_text="100%")).to_be_visible()
    _check(page, "Armed firmware projection")
    activity.click()
    _button(work, "Open Firmware →").click()
    expect(page.get_by_role("heading", name="Progress")).to_be_visible()
    page.locator("button.summary[aria-expanded=false]").click()
    page.get_by_text("Timing and approval").click()
    expect(page.get_by_text("Armed by admin", exact=False)).to_be_visible()
    expect(page.get_by_role("table", name="Device results")).to_contain_text("192.0.2.31")
    expect(page.get_by_text("Window opens", exact=True)).to_be_visible()
    _check(page, "Inspect armed rollout")
    _button(page, "Cancel rollout").click()
    _button(dialog, "Cancel rollout").click()
    expect(page.get_by_text("Cancel accepted", exact=False)).to_be_visible()
    cdp.send("WebAuthn.clearCredentials", {"authenticatorId": authenticator})
    cdp.send("WebAuthn.addCredential", {"authenticatorId": authenticator, "credential": saved})
    _button(page, "More").click()
    page.get_by_role("button", name="Arming keys").click()
    _button(page.locator(".item").filter(has_text="Browser · Passkey"), "Revoke").click()
    _button(dialog, "Revoke key").click()
    expect(page.get_by_text("Key revoked.")).to_be_visible()
    assert len([k for k in admin_client.get("/api/arming/keys").json() if not k["revoked_at"]]) == 1
    _button(page, "Firmware").click()
    _button(page, "View uploads").click()
    page.locator("summary").filter(has_text="sysupgrade.bin").click()
    _button(page, "Manual rollout · 192.0.2.31").click()
    _button(dialog, "Create manual rollout").click()
    manual = page.locator("section").filter(has_text="Manual")
    manual.locator("button.summary[aria-expanded=false]").click()
    expect(_button(manual, "Step")).to_be_disabled()
    _button(manual, "Arm rollout").click()
    _button(dialog, "Verify and arm").click()
    expect(_button(manual, "Step")).to_be_enabled()
    _check(page, "Manual rollout")
    def hold_step(route):
        assert route.request.method == "POST"
        with sqlite3.connect(manager.db_path) as db:
            row = db.execute("SELECT id FROM firmware_rollouts WHERE scheduled=0").fetchone()
            assert route.request.url.endswith(f"/rollouts/{row[0]}/step")
            db.execute(
                "UPDATE firmware_rollouts SET status='held', held_reason='fixture', held_device_id=? WHERE id=?",
                (device, row[0]),
            )
        route.fulfill(json={"status": "held"})

    page.route("**/api/firmware/rollouts/*/step", hold_step)
    _button(manual, "Step").click()
    _button(dialog, "Step rollout").click()
    expect(_button(manual, "Resume")).to_be_visible()
    _button(page, "Overview").click()
    expect(activity).to_contain_text("Held")
    activity.click()
    expect(work.get_by_role("heading", name="held")).to_be_visible()
    expect(work.get_by_text("fixture")).to_be_visible()
    expect(work.get_by_text("192.0.2.31 · TNA-301")).to_be_visible()
    assert admin_client.get("/api/firmware/live").json()["counts"] == {
        "completed": 0, "active": 0, "queued": 0, "held": 1,
    }
    _check(page, "Held work")
    work.get_by_role("link", name="192.0.2.31 · Held").click()
    manual.get_by_text("Timing and approval").click()
    expect(manual.get_by_text("Manual rollout created")).to_be_visible()
    _button(manual, "Resume").click()
    _button(dialog, "Resume rollout").click()
    expect(manual.get_by_text("running", exact=True)).to_be_visible()
    _button(page, "Overview").click()
    expect(activity).to_contain_text("1/1")
    activity.click()
    expect(work.get_by_text("1 of 1")).to_be_visible()
    expect(work.get_by_text("1.16.0.1 → 1.15.1.55177")).to_be_visible()
    expect(work.get_by_text("192.0.2.31 · TNA-301")).to_be_visible()
    with sqlite3.connect(manager.db_path) as db:
        attempt = db.execute(
            "INSERT INTO firmware_attempts(device_id,artifact_sha256,model,starting_version,target_version,state) "
            "SELECT device_id,artifact_sha256,model,starting_version,target_version,'reconnecting' "
            "FROM firmware_rollout_devices WHERE rollout_id=(SELECT id FROM firmware_rollouts WHERE scheduled=0)"
        )
        db.execute(
            "UPDATE firmware_rollout_devices SET status='in_flight', attempt_id=last_insert_rowid() "
            "WHERE rollout_id=(SELECT id FROM firmware_rollouts WHERE scheduled=0)"
        )
    expect(work.get_by_role("heading", name="Reconnecting")).to_be_visible(timeout=8500)
    expect(work.get_by_text("North ridge")).to_be_visible()
    expect(work.get_by_text(re.compile(r"\d+ s elapsed"))).to_be_visible()
    expect(work.get_by_text("About 5 min", exact=False)).to_be_visible()
    assert admin_client.get("/api/firmware/live").json()["counts"] == {
        "completed": 0, "active": 1, "queued": 0, "held": 0,
    }
    _check(page, "Running work")
    with sqlite3.connect(manager.db_path) as db:
        db.execute("UPDATE firmware_attempts SET state='succeeded' WHERE id=?", (attempt.lastrowid,))
        db.execute("UPDATE firmware_rollout_devices SET status='succeeded' WHERE attempt_id=?", (attempt.lastrowid,))
    expect(work.get_by_role("link", name="192.0.2.31 · Completed")).to_be_visible()
    with sqlite3.connect(manager.db_path) as db:
        db.execute(
            "UPDATE firmware_rollout_devices SET status='pending', attempt_id=NULL WHERE attempt_id=?",
            (attempt.lastrowid,),
        )
        db.execute("DELETE FROM firmware_attempts WHERE id=?", (attempt.lastrowid,))
    _button(work, "Open Firmware →").click()
    manual.locator("button.summary[aria-expanded=false]").click()
    _button(manual, "Cancel rollout").click()
    _button(dialog, "Cancel rollout").click()
    expect(_button(manual, "Step")).to_have_count(0)
    _button(page, "Config").click()
    _button(page, "Manage standards and fixes").click()
    page.get_by_label("Server address").fill("time.example")
    job = {"job_id": 12, "window_key": "fixture", "plan_digest": "cd" * 32}

    def approve_config(route):
        assert route.request.headers["idempotency-key"]
        assert route.request.post_data_json["draft"]["standard"] == {"ntp": "time.example"}
        assert route.request.post_data_json["proof"] == "fixture"
        route.fulfill(json=job)

    page.route("**/api/config-jobs/preview", lambda route: route.fulfill(json={
        "state": "eligible", "change_class": "Safe", "proof": "fixture",
        "targets": [{"vendor": "tachyon", "model": "TNA-301", "class": "Safe", "held": False}],
    }))
    page.route("**/api/config-jobs/approve", approve_config)
    job_status = {"state": "queued"}

    def run_config(route):
        job_status.update(
            state="uncertain",
            hold_reason="Write outcome unconfirmed. Verify device state before retrying.",
        )
        route.fulfill(status=409, json={"detail": "This configuration job is not eligible to run now."})

    page.route("**/api/config-jobs/12", lambda route: route.fulfill(json=job_status))
    page.route("**/api/config-jobs/12/run", run_config)
    _button(page, "Preview changes").click()
    _button(page, "Approve preview").click()
    _button(page, "Arm config job").click()
    _button(dialog, "Verify and arm").click()
    expect(_button(page, "Run approved job")).to_be_enabled()
    grants = admin_client.get("/api/arming/grants").json()
    assert any(g["plan_digest"] == job["plan_digest"] and g["window_key"] == job["window_key"] for g in grants)
    _check(page, "Armed config job")
    _button(page, "Run approved job").click()
    expected_conflicts.add(manager.url + "/api/config-jobs/12/run")
    _button(dialog, "Apply changes").click()
    expect(dialog).not_to_be_visible()
    expect(page.get_by_text("Job status · uncertain")).to_be_visible()
    expect(page.get_by_text(job_status["hold_reason"])).to_be_visible()
    expect(_button(page, "Run approved job")).to_have_count(0)
    cdp.detach()


@pytest.mark.known_bug(
    reason="Python v1 does not serve the SvelteKit console.",
    issue="https://github.com/sixtyops/manager/issues/1499",
)
@pytest.mark.parametrize("console_page", BROWSER_SIZES, indirect=True)
@pytest.mark.parametrize("scheme", ["light", "dark"])
def test_onboarding(manager, admin_password, console_page, scheme):
    from playwright.sync_api import expect

    page = console_page
    page.emulate_media(color_scheme=scheme)
    page.goto(manager.url + "/setup")
    _check(page, "Setup")
    page.get_by_label("Your username").fill("test.admin")
    page.get_by_label("New password").fill(admin_password)
    page.get_by_label("Confirm password").fill(admin_password)
    _button(page, "Set password").click()
    expect(page).to_have_url(manager.url + "/login")
    _check(page, "Sign in")
    page.get_by_label("Username").fill("test.admin")
    page.get_by_label("Password").fill(admin_password)
    _button(page, "Sign in").click()
    expect(page).to_have_url(manager.url + "/")
    _button(page, "Create backup password").click()
    page.get_by_label("Paste backup password to confirm").fill(
        page.locator("#recovery-key-value").inner_text()
    )
    _button(page, "Verify backup password").click()
    expect(page.get_by_label("Paste backup password to confirm")).to_have_count(0)
    assert page.request.get(manager.url + "/api/recovery/status").json()["status"] == "verified"
    dialog = page.get_by_role("dialog")
    _button(page, "Add radio").click()
    expect(dialog.get_by_label("IP address")).to_be_visible()
    _button(dialog, "Cancel").click()
    _button(page, "Fleet").click()
    expect(_button(page, "Add site")).to_have_count(0)
    assert page.evaluate(
        "fetch('/api/sites', {method: 'POST', headers: {'Content-Type': 'application/json'},"
        " body: JSON.stringify({name: 'North ridge'})}).then(r => r.ok)"
    )
    page.reload()
    _button(page, "Fleet").click()
    expect(page.get_by_role("heading", name="North ridge")).to_be_visible()
    for transport, port, ip in [("tls", 443, "192.0.2.31"), ("ssh", 22, "192.0.2.32")]:
        page.route("**/api/devices/probe-tls", lambda route: route.fulfill(json={
            "ip": ip, "pin_transport": transport, "port": port, "fingerprint": "ab" * 32,
        }), times=1)
        _button(page, "Add radio").click()
        dialog.get_by_label("IP address").fill(ip)
        dialog.get_by_label("Radio username").fill("test")
        dialog.get_by_label("Radio password").fill("synthetic-radio-password")
        _button(dialog, "Check fingerprint").click()
        expect(dialog.get_by_text("Check the " + transport.upper(), exact=False)).to_be_visible()
        _check(page, "Verify " + transport)
        _button(dialog, "Trust and connect").click()
        expect(dialog).not_to_be_visible()
        page.get_by_label("Find a site or device").fill(ip)
        details = _button(page, "Details for " + ip)
        details.click()
        expect(dialog.get_by_label("Radio password")).to_have_value("")
        _check(page, "Edit radio")
        dialog.get_by_role("combobox", name="Site", exact=True).select_option(label="North ridge")
        _button(dialog, "Save radio").click()
        expect(dialog).not_to_be_visible()
        expect(page.get_by_role("heading", name="North ridge")).to_be_visible()
        details.click()
        _button(dialog, "Remove radio").click()
        expect(dialog).to_have_accessible_name("Remove radio?")
        _check(page, "Remove radio")
        _button(dialog, "Remove radio").click()
        expect(details).to_have_count(0)
        page.get_by_label("Find a site or device").clear()

    _button(page, "Config").click()
    _button(page, "Manage standards and fixes").click()
    for value in ["time.example", "time2.example"]:
        field = page.get_by_label("Server address")
        field.fill(value)
        _button(page, "Save standard").click()
        _button(dialog, "Save standard").click()
        expect(page.get_by_text(value, exact=True)).to_be_visible()
        _button(page, "Edit ntp").click()
        expect(field).to_have_value(value)
    _button(page, "Preview changes").click()
    expect(page.get_by_text("No matching devices.")).to_be_visible()
    expect(_button(page, "Approve preview")).to_have_count(0)
    _check(page, "Config preview")
    _button(page, "More").click()
    page.get_by_role("button", name="Users").click()
    page.get_by_label("Username").fill("fixture.viewer")
    page.get_by_label("Initial password").fill(admin_password)
    _button(page, "Create user").click()
    role = page.get_by_label("Role for fixture.viewer")
    expect(role).to_have_value("viewer")
    role.select_option("operator")
    _button(dialog, "Change role").click()
    expect(role).to_have_value("operator")
    row = page.locator(".item").filter(has_text="fixture.viewer")
    for action, status in [("Disable", "Disabled"), ("Enable", "Active")]:
        _button(row, action).click()
        _button(dialog, action + " user").click()
        expect(row.get_by_text(status)).to_be_visible()
    _check(page, "User roles and status")
    _button(page, "More").click()
    page.get_by_role("button", name="System settings").click()
    page.get_by_label("Concurrent polls").fill("16")
    page.get_by_role("combobox", name="Temperature unit").select_option("c")
    _button(page, "Review changes").click()
    _button(dialog, "Save changes").click()
    expect(dialog).not_to_be_visible()
    settings = page.request.get(manager.url + "/api/settings").json()["settings"]
    assert settings["temperature_unit"] == "c"
    assert settings["poller_concurrency"] == "16"
    _button(page, "More").click()
    page.get_by_role("button", name="Activity history").click()
    page.get_by_label("Action", exact=True).fill("settings.update")
    _button(page, "Filter events").click()
    expect(page.get_by_text("settings.update", exact=True).first).to_be_visible()


@pytest.mark.known_bug(
    reason="Python v1 does not serve the SvelteKit console.",
    issue="https://github.com/sixtyops/manager/issues/1524",
)
@pytest.mark.parametrize("console_page", BROWSER_SIZES, indirect=True)
def test_overview_offline_cpes(manager, admin_client, console_page):
    import re
    from playwright.sync_api import expect

    from acceptance.test_inventory import verify_inventory_recovery

    verify_inventory_recovery(admin_client)
    page = console_page
    page.emulate_media(color_scheme="dark" if page.viewport_size["width"] in (466, 1280) else "light")
    page.context.add_cookies([{
        "name": "session_id", "value": admin_client.cookies["session_id"], "url": manager.url,
    }])
    ap = {"id": 1, "role": "ap", "ip": "192.0.2.11", "status": "online", "cpes": [
        {"id": 2, "role": "cpe", "ip": "192.0.2.12", "status": "offline"},
    ]}
    site = {"id": 1, "name": "North ridge", "aps": [ap], "routers": [], "switches": [],
            "unlinked_cpes": [{"id": 3, "role": "cpe", "ip": "192.0.2.13", "status": "offline"}]}
    page.route("**/api/topology", lambda route: route.fulfill(json={"sites": [site]}))
    page.route("**/api/firmware/releases", lambda route: route.fulfill(json={"families": [{
        "vendor": "tachyon", "family": "tna-30x", "label": "Tachyon TNA-30x", "models": ["TNA-301"],
        "device_count": 1, "releases": [],
    }]}))
    page.goto(manager.url)
    main = page.get_by_role("main")
    step = page.get_by_role("region", name="Next step")
    cpes = main.get_by_role("button", name="2 CPEs offline")
    expect(cpes).to_be_visible()
    expect(main.locator(".red")).to_have_count(0)
    timing = main.get_by_role("button", name="Set maintenance window")
    expect(timing).to_be_visible()
    _check(page, "Offline CPEs with schedule off")
    cpes.click()
    expect(page.get_by_role("heading", name="Offline CPEs")).to_be_visible()
    expect(page.get_by_role("link", name="192.0.2.1")).to_have_count(2)
    expect(page.get_by_text("192.0.2.11", exact=False)).to_have_count(0)
    linked = main.get_by_role("listitem").filter(has_text="192.0.2.12")
    expect(linked.get_by_text("CPE", exact=True)).to_have_attribute("title", "CPE linked to parent AP 192.0.2.11")
    _check(page, "Offline CPE list")
    _button(page, "Overview").click()
    timing.click()
    expect(page.get_by_role("heading", name="Options")).to_be_visible()

    ap["status"] = "offline"
    _button(page, "Overview").click()
    expect(timing).to_be_visible()
    expect(cpes).to_be_visible()
    expect(main.get_by_text("1 AP offline", exact=False)).to_be_visible()
    expect(main.locator(".red")).to_have_count(0)
    expect(_button(step, "Resolve connectivity")).to_have_count(0)

    start = 1_800_000_000_000
    window = {"enabled": True, "timezone": "UTC", "start_utc_ms": start,
              "cutoff_utc_ms": start + 1_800_000, "window_end_utc_ms": start + 3_600_000}
    plan = {"window": window, "curve": {"preset": "all", "order": [0], "stages": [0]}, "fleet": {"total": 3, "on_target": 1, "without_target": 1},
            "groups": [{"device_count": 1, "target_version": "1.2.3.4"},
                       {"device_count": 1, "blocked_reason": "No verified target for this family."}]}
    data = {"now_ms": start - 60_000, "seconds_per_update": 300,
            "windows": [[start, start + 3_600_000]], "hourly": []}
    page.route("**/api/firmware/plan-preview", lambda route: route.fulfill(json=plan))
    page.route("**/api/firmware/overview", lambda route: route.fulfill(json=data))
    page.reload()
    expect(_button(step, "Review updates")).to_be_visible()
    expect(main.locator(".red")).to_have_count(0)
    expect(main.get_by_text("Maintenance window", exact=True)).to_be_visible()
    expect(main.get_by_role("button", name="Config drift")).to_be_visible()
    expect(main.get_by_role("region", name="Activity")).to_have_count(0)
    chart = main.get_by_role("region", name="Fleet on desired version")
    expect(chart.get_by_text("1 of 3 devices on target")).to_be_visible()
    expect(chart.locator("svg text").filter(has_text="33%")).to_be_visible()
    expect(chart.locator("svg text").filter(has_text="67%")).to_be_visible()
    expect(chart.locator("svg text").filter(has_text="100%")).to_have_count(0)
    expect(chart.get_by_text("Forecast", exact=True)).to_be_visible()
    expect(chart.locator("svg rect")).to_have_count(0)
    expect(chart.locator("svg path[stroke-dasharray]")).to_have_attribute("d", re.compile(r"M[^L]+L"))
    expect(chart.get_by_role("button", name="1 without a target · Review devices")).to_be_visible()
    expect(chart.locator("svg circle").first).to_have_attribute("fill", "var(--iris)")
    card_color = chart.evaluate("e => getComputedStyle(e.closest('.surface')).backgroundColor")
    expect(chart.locator("svg circle").last).to_have_css("fill", card_color)
    expect(chart.locator("li")).not_to_be_visible()
    chart.locator("summary").press("Enter")
    expect(chart.locator("li")).to_contain_text("2 / 3 · 67%")
    chart.locator("summary").press("Enter")
    _check(page, "Offline AP before maintenance")

    data["now_ms"] = start
    data["hourly"] = [[start // 1000, 2, 0, 0]]
    page.reload()
    expect(main.get_by_text("Window open")).to_be_visible()
    expect(main.get_by_role("slider", name="Updates history")).to_be_visible()
    activity = main.get_by_role("region", name="Activity")
    expect(_button(activity, "30D")).to_have_attribute("aria-pressed", "true")
    compare = activity.get_by_role("checkbox", name="Last year")
    expect(compare).not_to_be_checked()
    prior = activity.get_by_text("0 last year", exact=True)
    expect(prior).not_to_be_visible()
    compare.check()
    expect(prior).to_be_visible()
    compare.uncheck()
    expect(prior).not_to_be_visible()
    expect(step.get_by_role("heading", name="1 AP offline")).to_be_visible()
    expect(cpes).to_be_visible()
    expect(main.locator(".red")).to_have_count(1)
    expect(main.locator(".red")).to_contain_text("1 AP offline")
    _check(page, "AP and CPE outages")
    _button(step, "Resolve connectivity").click()
    expect(page.get_by_role("heading", name="Fleet alerts")).to_be_visible()
    expect(page.get_by_role("link", name="192.0.2.11")).to_be_visible()
    ap["status"] = "online"
    _button(page, "Overview").click()
    expect(_button(step, "Review updates")).to_be_visible()
    expect(cpes).to_be_visible()
    expect(main.locator(".red")).to_have_count(0)

    page.evaluate("""() => {
        const request = window.fetch.bind(window);
        window.fetch = (url, options) => {
            if (url !== "/api/topology") return request(url, options);
            window.fetch = request;
            return Promise.resolve(new Response("{}", {status: 503}));
        };
        document.dispatchEvent(new Event("visibilitychange"));
    }""")
    expect(main.get_by_text("Could not refresh fleet health", exact=False)).to_be_visible()
    expect(main.get_by_text("Window open")).to_be_visible()
    expect(_button(step, "Review updates")).to_be_visible()
    expect(main.get_by_role("button", name="Config drift")).to_be_visible()
    expect(_button(step, "Add radio")).to_have_count(0)
    expect(chart).to_be_visible()
    _button(main, "Retry").click()
    expect(cpes).to_be_visible()
    expect(main.get_by_role("alert")).to_have_count(0)

    page.route("**/api/config/stop", lambda route: route.fulfill(json={"stopped": True}))
    page.reload()
    expect(step.get_by_role("heading", name="Updates paused")).to_be_visible()
    expect(chart.get_by_text("1 of 3 devices on target")).to_be_visible()
    expect(chart.get_by_text("Forecast", exact=True)).to_have_count(0)
    expect(chart.locator("svg text")).to_have_count(0)

    page.unroute("**/api/config/stop")
    plan["fleet"] = {"total": 40, "on_target": 1, "without_target": 1}
    plan["groups"][0]["device_count"] = 38
    data["windows"] = [[at, at + 1_800_000] for at in (start + i * 86_400_000 for i in range(7))]
    page.reload()
    chart.locator("summary").press("Enter")
    expect(chart.locator("li")).to_have_count(6)
    chart.get_by_role("button", name="Later").press("Enter")
    expect(chart.locator("li")).to_have_count(1)
    expect(chart.locator("li")).to_contain_text("39 / 40")
    expect(chart.get_by_role("button", name="Later")).to_be_disabled()
    chart.get_by_role("button", name="Earlier").press("Enter")
    expect(chart.locator("li")).to_have_count(6)
    _check(page, "Expanded forecast")

    chart.get_by_role("button", name="Review devices").click()
    expect(main.get_by_role("heading", name="Devices without a firmware target")).to_be_visible()
    expect(main.get_by_role("listitem")).to_have_count(3)
    _button(page, "Overview").click()
    plan["groups"][1].update(vendor="tachyon", family="tna-30x", model="TNA-301")
    page.reload()
    chart.get_by_role("button", name="Set target for TNA-301").click()
    expect(main.get_by_role("tab", name="Tachyon")).to_have_attribute("aria-selected", "true")
    expect(page).to_have_url(manager.url + "/#versions/tachyon/tna-30x")


@pytest.mark.parametrize("console_page", BROWSER_SIZES, indirect=True)
@pytest.mark.parametrize("scheme", ["light", "dark"])
def test_fleet(manager, admin_client, console_page, scheme):
    import sqlite3

    from playwright.sync_api import expect

    from acceptance.test_inventory import verify_inventory_recovery

    verify_inventory_recovery(admin_client)
    north, south = [
        admin_client.post("/api/sites", json={"name": name}).json()["id"]
        for name in ("North ridge", "South ridge")
    ]
    fields = {
        "site_id": north, "model": "TNA-301", "vendor": "tachyon",
        "username": "test", "password": "synthetic-device-password", "role": "ap",
    }
    ap, child, other = "192.0.2.31", "192.0.2.32", "192.0.2.33"
    parent = admin_client.post("/api/devices", json={**fields, "ip": ap}).json()["id"]
    assert admin_client.post("/api/devices", json={
        **fields, "ip": child, "role": "cpe", "parent_device_id": parent,
    }).status_code == 200
    assert admin_client.post("/api/devices", json={
        **fields, "ip": other, "site_id": south,
    }).status_code == 200
    with sqlite3.connect(manager.db_path) as db:
        db.execute("UPDATE devices SET observed_at=unixepoch(), measured_status='online', "
                   "poll_revision=poll_revision+1, next_poll_at=unixepoch()+3600, last_error=NULL, "
                   "firmware_version='1.15.1 rev 55177'")
        db.execute("UPDATE devices SET pending_fingerprint=zeroblob(32), pin_transport='tls' WHERE ip=?", (ap,))
        db.execute("UPDATE devices SET measured_status='offline', last_error='connection_failed', "
                   "hostname='ridge-cpe', firmware_version='1.9.0.11000' WHERE ip=?", (child,))
    page = console_page
    page.emulate_media(color_scheme=scheme)
    page.context.add_cookies([{
        "name": "session_id", "value": admin_client.cookies["session_id"], "url": manager.url,
    }])
    page.route("**/api/firmware/releases", lambda route: route.fulfill(json={"families": [{
        "vendor": "cambium", "family": "epmp-ac", "label": "Cambium AC", "models": ["ePMP AC"],
        "device_count": 0, "releases": [],
    }, {
        "vendor": "tachyon", "family": "tna-30x", "label": "Tachyon TNA-30x", "models": ["TNA-301"],
        "device_count": 3, "target": {"version": "1.15.1.55177", "pinned": True},
        "latest_stable": {"version": "1.16.0.1"},
        "releases": [{"version": "1.16.0.1", "downloaded": True, "channel": "stable"}],
    }]}))
    page.goto(manager.url + "/#fleet")
    main = page.get_by_role("main")
    expect(main.get_by_role("link", name="Download fleet configs")).to_have_attribute(
        "href", "/api/configs/export"
    )
    links = main.get_by_role("listitem").get_by_role("link")
    expect(links).to_have_count(3)
    if page.viewport_size["width"] >= 890:
        assert main.get_by_role("listitem").evaluate_all(
            "(rows) => rows.every(row => row.getBoundingClientRect().height <= 46)"
        )
    marks = main.get_by_role("img", name="Tachyon")
    expect(marks).to_have_count(3)
    assert marks.nth(0).bounding_box()["x"] == marks.nth(1).bounding_box()["x"]
    expect(main.get_by_text("TNA-301", exact=False)).to_have_count(3)
    expect(links.nth(0)).to_have_attribute("href", "https://" + ap + "/")
    expect(links.nth(1)).to_have_attribute("href", "https://" + child + "/")
    expect(links.nth(1)).to_have_attribute("target", "_blank")
    expect(links.nth(1)).to_contain_text("↗")
    expect(links.nth(1)).to_have_css("text-decoration-line", "none")
    expect(_button(main, "Trust TLS pin for " + ap)).to_be_visible()
    expect(main.get_by_text("connection failed")).to_be_visible()
    pending = "Update pending: 1.9.0.11000 → 1.15.1.55177"
    arrow = main.get_by_role("img", name=pending)
    arrow.hover()
    expect(arrow).to_have_attribute("title", pending)
    expect(main.get_by_text("connection failed")).to_have_attribute("title", "Device error: connection failed")
    expect(main.get_by_text("CPE", exact=True)).to_have_attribute("title", "CPE linked to parent AP " + ap)
    expect(_button(main, "Trust TLS pin for " + ap)).to_have_attribute("title", "Verify TLS fingerprint for " + ap)
    expect(main.get_by_text("1.15.1.55177", exact=False)).to_have_count(0)
    for row, status in zip(main.get_by_role("listitem").all(), ["TLS certificate awaiting approval", "Offline", "Online"], strict=True):
        icon = row.get_by_role("img", name=status, exact=True)
        expect(icon).to_have_attribute("title", status)
        icon.hover()
        assert icon.bounding_box()["x"] < row.get_by_role("link").bounding_box()["x"]
    hostname = main.get_by_text("ridge-cpe", exact=True)
    expect(hostname).to_be_visible()
    name_box = hostname.bounding_box()
    ip_box = links.nth(1).bounding_box()
    assert name_box["x"] + name_box["width"] <= ip_box["x"]
    assert int(links.nth(1).evaluate("a => getComputedStyle(a).fontWeight")) < int(
        hostname.evaluate("node => getComputedStyle(node).fontWeight")
    )
    if page.viewport_size["width"] > 760:
        left_edges = links.evaluate_all("links => links.map(a => a.getBoundingClientRect().left)")
        assert max(left_edges) - min(left_edges) <= 1
    else:
        assert abs(name_box["x"] - marks.nth(1).bounding_box()["x"] - 28) <= 1
        right_edges = links.evaluate_all("links => links.map(a => a.getBoundingClientRect().right)")
        assert max(right_edges) - min(right_edges) <= 1
    expect(main.get_by_role("img", name="Up to date (1.15.1 rev 55177)")).to_have_count(2)
    assert page.evaluate("getComputedStyle(document.documentElement).colorScheme") == scheme
    assert main.locator("button:visible, a:visible, input:visible").evaluate_all(
        "(nodes) => nodes.every(n => n.getBoundingClientRect().height >= 44)"
    )
    assert page.get_by_role("navigation").evaluate("""nav => {
        const rect = nav.getBoundingClientRect();
        return nav.contains(document.elementFromPoint(rect.left + rect.width / 2, rect.top + 10));
    }""")
    _check(page, "Fleet " + scheme)
    if output := os.environ.get("MANAGER_UI_SCREENSHOT_DIR"):
        Path(output).mkdir(parents=True, exist_ok=True)
        page.screenshot(path=str(Path(output) / f"fleet-{page.viewport_size['width']}-{scheme}.png"))
    if page.viewport_size["width"] == 466:
        bottom = page.get_by_role("navigation").bounding_box()["y"]
        for row in main.get_by_role("listitem").all():
            box = row.bounding_box()
            assert box["y"] + box["height"] <= bottom
            row.get_by_role("link").click(trial=True)
    for name, preset in [("North ridge", "14d"), (ap, "7d")]:
        snooze = _button(main, "Snooze updates for " + name)
        expect(snooze).to_have_attribute("title", "Snooze updates")
        snooze.click()
        dialog = page.get_by_role("dialog", name="Snooze updates for " + name)
        if name == ap:
            page.mouse.click(2, 2)
            expect(dialog).to_be_hidden()
            snooze.click()
        expect(dialog.get_by_role("button")).to_have_text(["7d", "14d", "30d", "Cancel"])
        dialog.get_by_label("Reason (optional)").fill("Tower climb")
        _button(dialog, preset).click()
        resume = _button(main, "Resume now for " + name)
        expect(resume).to_be_visible()
        expect(main.get_by_title("Tower climb").first).to_be_visible()
        resume.click()
        expect(_button(main, "Snooze updates for " + name)).to_be_visible()
    _button(main, "Details for " + child).click()
    expect(page.get_by_role("dialog")).to_contain_text(child)
    expect(page.get_by_role("dialog")).to_contain_text("Firmware 1.9.0.11000 → 1.15.1.55177")
    page.keyboard.press("Escape")
    toggle = main.get_by_role("button", name=re.compile(r"^Filters"))
    expect(toggle).to_have_attribute("aria-expanded", "false")
    expect(_button(main, "Offline")).not_to_be_visible()
    toggle.click()
    expect(toggle).to_have_attribute("aria-expanded", "true")
    _check(page, "Fleet filters " + scheme)
    for name, matches in [
        ("Needs attention", [ap, child]), ("Offline", [child]), ("Needs trust", [ap]),
        ("Out of date", [child]),
    ]:
        _button(main, name).click()
        expect(links).to_have_count(len(matches))
        for ip in matches:
            expect(main.get_by_role("link", name=ip)).to_be_visible()
        _button(main, name).click()
        expect(links).to_have_count(3)
    site_select = main.get_by_role("combobox", name="Site")
    site_select.select_option(label=_site_label(main, "South ridge"))
    expect(links).to_have_count(1)
    expect(main.get_by_role("link", name=other)).to_be_visible()
    _button(main, "Clear filters").click()
    expect(links).to_have_count(3)
    _button(main, "Offline").click()
    site_select.select_option(label=_site_label(main, "North ridge"))
    expect(toggle).to_contain_text("2")
    expect(links).to_have_count(1)
    expect(_button(main, "Remove filter Offline")).to_be_visible()
    expect(_button(main, "Remove filter North ridge")).to_be_visible()
    page.keyboard.press("Escape")
    expect(toggle).to_have_attribute("aria-expanded", "false")
    expect(toggle).to_be_focused()
    _button(main, "Remove filter Offline").click()
    _button(main, "Clear").click()
    expect(main.get_by_role("list", name="Active filters")).to_have_count(0)
    expect(links).to_have_count(3)
    expect(main.get_by_role("button", name="Refresh", exact=True)).to_have_count(0)
    search = main.get_by_role("searchbox")
    search.fill("RIDGE-CPE")
    expect(main.get_by_text("ridge-cpe", exact=True)).to_be_visible()
    expect(links).to_have_count(1)
    search.fill(child)
    expect(links).to_have_count(1)
    expect(main.get_by_text("AP " + ap, exact=False)).to_be_visible()
    search.clear()
    page.evaluate("""() => {
        window.pinClicks = 0;
        document.addEventListener("click", () => window.pinClicks++, {capture:true});
    }""")
    pin = _button(main, "Trust TLS pin for " + ap)
    pin.click()
    dialog = page.get_by_role("dialog")
    expect(dialog).to_contain_text("00" * 32)
    _check(page, "Trust fingerprint " + scheme)
    _button(dialog, "Trust radio").click()
    expect(pin).to_have_count(0)
    expect(dialog).not_to_be_visible()
    assert page.evaluate("window.pinClicks") == 2
    with sqlite3.connect(manager.db_path) as db:
        assert db.execute("SELECT pending_fingerprint, pinned_fingerprint FROM devices WHERE ip=?", (ap,)).fetchone() == (None, bytes(32))

    radio = main.get_by_role("listitem").filter(has_text="ridge-cpe")
    radio.get_by_role("button", name="Change target for Tachyon", exact=False).click()
    expect(main.get_by_role("tab", name="Tachyon")).to_have_attribute("aria-selected", "true")
    picker = main.get_by_role("combobox", name="Target version for Tachyon TNA-30x")
    expect(picker).to_be_focused()
    stored = picker.input_value()
    picker.select_option("follow")
    expect(_button(page.get_by_role("dialog"), "Follow latest stable")).to_be_visible()
    page.keyboard.press("Escape")
    expect(picker).to_have_value(stored)
    _check(page, "Linked firmware family")
    expect(main.get_by_role("tab", name="Tachyon")).to_contain_text("· 3")
    expect(main.get_by_role("tab", name="Cambium")).to_have_count(0)
    expect(main.get_by_role("heading", name="Cambium AC")).to_have_count(0)


@pytest.mark.parametrize("console_page", [*BROWSER_SIZES, (320, 568), (375, 812), (430, 932)], indirect=True)
@pytest.mark.parametrize("scheme", ["light", "dark"])
def test_fleet_vendor_marks(manager, admin_client, console_page, scheme):
    from playwright.sync_api import expect

    from acceptance.test_inventory import verify_inventory_recovery

    verify_inventory_recovery(admin_client)
    page = console_page
    page.emulate_media(color_scheme=scheme)
    page.context.add_cookies([{
        "name": "session_id", "value": admin_client.cookies["session_id"], "url": manager.url,
    }])
    models = {
        "Tachyon": "TNA-301", "Cambium": "ePMP 3000", "Ubiquiti": "Wave AP",
        "MikroTik": "L009", "Netgear": "GS108",
    }
    site = {
        "id": 1, "name": "North ridge", "routers": [], "switches": [], "unlinked_cpes": [],
        "aps": [{"id": i, "site_id": 1, "ip": f"192.0.2.{i}", "cpes": [], "role": "ap",
                 "vendor": vendor.lower(), "model": model, "status": "online"}
                for i, (vendor, model) in enumerate(models.items(), 1)],
    }
    router, switch = site["aps"][-2:]
    del router["cpes"], switch["cpes"]
    site["routers"] = [{**router, "role": "router"}]
    site["switches"] = [{**switch, "role": "switch"}]
    site["aps"] = site["aps"][:3]
    site["aps"][1]["hostname"] = "north-ridge-cambium-sector-03"
    page.route("**/api/topology", lambda route: route.fulfill(json={"sites": [site]}))
    page.goto(manager.url + "/#fleet")
    main = page.get_by_role("main")
    for vendor in ("Tachyon", "Cambium", "Ubiquiti", "MikroTik"):
        expect(main.get_by_role("img", name=vendor, exact=True)).to_be_visible()
    switch_row = main.get_by_role("listitem").filter(has_text="GS108")
    if page.viewport_size["width"] > 760:
        expect(switch_row.get_by_text("netgear", exact=True)).to_be_visible()
    else:
        expect(switch_row.get_by_role("img", name="netgear")).to_be_visible()
        for row in main.get_by_role("listitem").all():
            assert row.evaluate("""row => {
                const rect = selector => row.querySelector(selector).getBoundingClientRect();
                const outer = row.getBoundingClientRect();
                const name = rect('.hostname, .role'), model = rect('.model-text');
                const ip = rect('a'), firmware = rect('.firmware'), arrow = rect(':scope > .icon-button');
                const center = box => (box.top + box.bottom) / 2;
                return Math.abs(rect('.health').left - outer.left - 12) <= 1 &&
                    Math.abs(name.left - model.left) <= 1 &&
                    Math.abs(ip.right - firmware.right) <= 1 &&
                    Math.abs(ip.right - arrow.left) <= 1 &&
                    Math.abs(center(arrow) - center(ip)) <= 1 &&
                    name.right + 12 <= ip.left && model.right + 12 <= firmware.left &&
                    model.top - name.bottom >= 2 && model.top - name.bottom <= 6 &&
                    outer.bottom - model.bottom >= 12 && outer.height <= 89;
            }""")
    expect(main.get_by_role("listitem")).to_have_count(5)
    long_row = main.get_by_role("listitem").filter(has_text="north-ridge-cambium-sector-03")
    hostname = long_row.get_by_text("north-ridge-cambium-sector-03", exact=True)
    expect(hostname).to_have_attribute("title", "north-ridge-cambium-sector-03")
    if page.viewport_size["width"] <= 760:
        assert long_row.evaluate("""row => {
            const box = selector => row.querySelector(selector).getBoundingClientRect();
            const name = box('.hostname'), ip = box('a'), model = box('.model');
            return name.width > 0 && name.right <= ip.left && name.top >= ip.top &&
                name.bottom <= ip.bottom && model.top >= ip.bottom && row.offsetHeight <= 90;
        }""")
    assert long_row.get_by_text("AP", exact=True).evaluate(
        "role => role.offsetHeight <= Math.ceil(parseFloat(getComputedStyle(role).lineHeight))"
    )
    expect(main.get_by_role("listitem").filter(has_text="North ridge")).to_have_count(0)
    assert main.get_by_role("listitem").get_by_role("link").evaluate_all(
        "(links) => links.map(a => a.hostname)"
    ) == [f"192.0.2.{i}" for i in (4, 5, 1, 2, 3)]
    _check(page, "Vendor marks " + scheme)
    if output := os.environ.get("MANAGER_UI_SCREENSHOT_DIR"):
        Path(output).mkdir(parents=True, exist_ok=True)
        page.screenshot(path=str(Path(output) / f"vendors-{page.viewport_size['width']}-{scheme}.png"))
    if page.viewport_size["width"] == 320:
        hostname.click()
        dialog = page.get_by_role("dialog")
        expect(dialog).to_contain_text("north-ridge-cambium-sector-03")
        dialog.get_by_role("button", name="Close", exact=True).click()
        site["aps"][1].update(ip="192.168.188.188", last_error="https_disabled")
        page.reload()
        http = main.locator('a[href="http://192.168.188.188/"]')
        expect(http).to_be_visible()
        for width in (320, 375, 430, 761, 860, 1024):
            page.set_viewport_size({"width": width, "height": 812})
            assert http.evaluate("""link => {
                const text = link.querySelector('.ip-text');
                const range = document.createRange();
                range.selectNodeContents(text);
                return range.getClientRects().length === 1 && text.scrollWidth <= text.clientWidth &&
                    link.getBoundingClientRect().right <= link.closest('li').getBoundingClientRect().right;
            }"""), width
        page.set_viewport_size({"width": 320, "height": 568})
    main.get_by_role("searchbox").fill("UBIQUITI")
    expect(main.get_by_role("listitem").get_by_role("link")).to_have_count(1)
    _button(main, "Details for 192.0.2.3").click()
    expect(page.get_by_role("dialog")).to_contain_text("Ubiquiti Wave AP")


@pytest.mark.parametrize("console_page", [(1440, 900), (375, 812), (320, 568)], indirect=True)
def test_fleet_native_versions(manager, admin_client, console_page):
    from playwright.sync_api import expect

    from acceptance.test_inventory import verify_inventory_recovery

    verify_inventory_recovery(admin_client)
    page = console_page
    page.context.add_cookies([{
        "name": "session_id", "value": admin_client.cookies["session_id"], "url": manager.url,
    }])
    devices = [
        ("ubiquiti", "Wave-Nano", "4.1.3"),
        ("cambium", "ePMP AC", "5.13.0-RC28"),
    ]
    families = [
        {"vendor": vendor, "family": vendor, "label": model, "models": [model],
         "target": {"version": version}, "releases": []}
        for vendor, model, version in devices
    ]
    cpes = [
        {"id": i, "site_id": 1, "ip": f"192.0.2.{i}", "role": "cpe", "vendor": vendor,
         "model": model, "status": "online", "firmware_version": version}
        for i, (vendor, model, version) in enumerate(devices, 1)
    ]
    site = {"id": 1, "name": "Ridge", "aps": [], "routers": [], "switches": [], "unlinked_cpes": cpes}
    page.route("**/api/topology", lambda route: route.fulfill(json={"sites": [site]}))
    page.route("**/api/firmware/releases", lambda route: route.fulfill(json={"families": families}))
    page.goto(manager.url + "/#fleet")
    main = page.get_by_role("main")
    for _, model, version in devices:
        row = main.get_by_role("listitem").filter(has_text=model)
        title = f"Up to date ({version})"
        check = row.get_by_role("img", name=title)
        expect(check).to_have_attribute("title", title)
        check.hover()
        glyph = check.locator("svg")
        expect(glyph).to_be_visible()
        assert glyph.evaluate("""svg => getComputedStyle(svg).color ===
            getComputedStyle(svg.closest('li').querySelector('.health.connected')).color""")
        expect(row).not_to_contain_text("→")
        expect(row.locator(".candidate, .gold")).to_have_count(0)
        expect(row.get_by_role("button", name="Change target")).to_have_attribute("title", title)
        badge = row.get_by_text("Unlinked")
        expect(badge).to_have_attribute("title", "CPE not linked to a parent AP")
        badge.hover()
    _check(page, "Fleet native versions")
    main.get_by_text("Unlinked").first.click()
    expect(page.get_by_role("dialog")).to_contain_text("Up to date (4.1.3)")


@pytest.mark.parametrize("console_page,scheme", [
    ((940, 760), "light"), ((390, 844), "dark"), ((320, 568), "light"), ((466, 678), "dark"),
], indirect=["console_page"])
def test_history(manager, admin_client, console_page, scheme):
    import sqlite3

    from playwright.sync_api import expect

    from acceptance.test_inventory import verify_inventory_recovery

    verify_inventory_recovery(admin_client)
    digest = "a" * 64
    with sqlite3.connect(manager.db_path) as db:
        db.execute("INSERT INTO firmware_artifacts(sha256,filename,size) VALUES(?,'test.bin',1)", (digest,))
        for rid, status, reason, affected in [(1, "complete", None, None), (2, "held", "failed", 2)]:
            db.execute(
                "INSERT INTO firmware_rollouts(id,status,window_key,cutoff_utc_ms,ramp_ordinal,job_id,"
                "scheduled,start_utc_ms,held_reason,held_device_id,updated_at,plan_digest) "
                "VALUES(?,?,?,1797354000000,1,?,1,1797351000000,?,?,'2026-12-15T16:35:00Z',?)",
                (rid, status, str(rid), str(rid), reason, affected, digest),
            )
            result = "succeeded" if rid == 1 else "failed"
            db.execute(
                "INSERT INTO firmware_attempts(id,device_id,artifact_sha256,model,starting_version,"
                "target_version,state,created_at,updated_at) VALUES(?,?,?,'TNA-301','1.15.1',"
                "'1.15.2',?,'2026-12-15T16:30:00Z','2026-12-15T16:34:00Z')",
                (rid, rid, digest, result),
            )
            db.execute(
                "INSERT INTO firmware_rollout_devices(rollout_id,position,device_id,site_id,kind,family,"
                "vendor,model,artifact_sha256,target_version,status,starting_version,attempt_id) "
                "VALUES(?,0,?,1,'cpe','tna-30x','tachyon','TNA-301',?,'1.15.2',?,'1.15.1',?)",
                (rid, rid, digest, result, rid),
            )
        db.executemany(
            "INSERT INTO firmware_rollout_devices(rollout_id,position,device_id,site_id,kind,family,"
            "vendor,model,artifact_sha256,target_version,status,starting_version) "
            "VALUES(2,?,?,1,'cpe',?,?,?,?,?,'succeeded',?)",
            [(1, 3, "tna-30x", "tachyon", "TNA-303X", digest, "1.15.2", "1.15.1"),
             (2, 4, "wave", "ubiquiti", "Wave-Nano", digest, "4.1.2", "4.1.1")],
        )
    page = console_page
    page.emulate_media(color_scheme=scheme)
    page.context.add_cookies([{
        "name": "session_id", "value": admin_client.cookies["session_id"], "url": manager.url,
    }])
    page.goto(manager.url + "/#progress")
    for label in ("Versions", "Options", "Progress"):
        tab = page.get_by_role("button", name=label, exact=True)
        expect(tab.locator("svg[aria-hidden=true] path[d]")).to_be_visible()
    held = page.locator("button.summary").filter(has_text="1 failed")
    expect(held).to_contain_text("1 failed")
    expect(page.get_by_role("button", name="Cancel rollout")).to_have_count(0)
    held.press("Enter")
    results = page.get_by_role("table", name="Device results")
    expect(results).to_contain_text("Failed")
    failed_group = page.get_by_role("button", name="Tachyon tna-30x")
    verified_group = page.get_by_role("button", name="Ubiquiti wave")
    expect(failed_group).to_have_attribute("aria-expanded", "true")
    expect(failed_group).to_contain_text("1 / 2")
    expect(verified_group).to_have_attribute("aria-expanded", "false")
    expect(results.get_by_role("cell", name="Target 1.15.2")).to_have_count(2)
    expect(results).to_contain_text("TNA-301")
    expect(results).to_contain_text("TNA-303X")
    expect(results).to_contain_text("4 min")
    if page.viewport_size["width"] <= 760:
        inspect = results.get_by_role("button", name="Update details for Device 2")
        expect(inspect).to_have_attribute("aria-expanded", "false")
        assert results.locator("tbody tr").evaluate_all("""rows => rows.every(row => {
            const rect = selector => row.querySelector(selector).getBoundingClientRect();
            const name = rect('.device-name'), model = rect('th small');
            return Math.abs(name.left - model.left) <= 1 && row.offsetHeight <= 90 &&
                Math.abs(rect('.result').right - rect('.to').right) <= 1 &&
                Math.abs(model.top - name.bottom - 4) <= 1;
        })""")
        inspect.press("Enter")
        expect(inspect).to_have_attribute("aria-expanded", "true")
        expect(results.get_by_text("4 min", exact=False).first).to_be_visible()
        expect(results.locator(".visible .ip")).to_be_visible()
        assert inspect.evaluate("""button => {
            const row = button.closest('tr').getBoundingClientRect();
            return row.bottom <= document.querySelector('nav').getBoundingClientRect().top;
        }""")
        _check(page, "Expanded result")
        inspect.click()
        expect(inspect).to_have_attribute("aria-expanded", "false")
    _check(page, "Failed device")
    failed_group.press("Enter")
    verified_group.click()
    expect(results).to_contain_text("Wave-Nano")
    expect(results.get_by_role("cell", name="Target 4.1.2")).to_be_visible()
    complete = page.locator("button.summary").filter(has_text="Window complete")
    expect(complete).to_contain_text("Window complete")
    expect(complete).to_contain_text("1 / 1 verified")
    expect(complete).to_contain_text("5 min")
    complete.click()
    expect(complete).to_contain_text("1.15.2")
    expect(results.get_by_role("columnheader", name="From")).to_be_attached()
    expect(results).to_contain_text("1.15.1")
    expect(page.get_by_text("First attempt")).to_be_hidden()
    expect(results.get_by_role("columnheader", name="Target")).to_be_attached()
    expect(results.get_by_role("cell", name="Target 1.15.2")).to_be_visible()
    expect(results.get_by_role("img", name="Verified")).to_be_visible()
    expect(page.get_by_role("button", name="Review next plan")).to_be_visible()
    _check(page, "Completed window")


def _concurrency_page(manager, admin_client, page, scheme, *, saved):
    """Open Schedule & safeguards with a mocked engine contract (`saved` None means no contract)."""
    import json
    import re

    from acceptance.test_inventory import verify_inventory_recovery

    verify_inventory_recovery(admin_client)
    assert admin_client.put("/api/settings", json={
        "schedule_enabled": "true", "timezone": "UTC", "schedule_days": "mon,tue,wed,thu,fri,sat,sun",
        "schedule_start_hour": "2", "schedule_end_hour": "5", "firmware_rollout_curve": "linear",
    }).status_code == 200
    page.emulate_media(color_scheme=scheme)
    page.context.add_cookies([{
        "name": "session_id", "value": admin_client.cookies["session_id"], "url": manager.url,
    }])
    state = {"limit": saved, "puts": []}

    def settings(route):
        if route.request.method == "PUT":
            body = route.request.post_data_json
            state["puts"].append(dict(body))
            if "firmware_linear_concurrency" in body:
                state["limit"] = body.pop("firmware_linear_concurrency")
            if not body:
                return route.fulfill(json={"status": "ok"})
            return route.fulfill(response=route.fetch(post_data=json.dumps(body)))
        response = route.fetch()
        data = response.json()
        if state["limit"] is None:
            data["settings"].pop("firmware_linear_concurrency", None)
        else:
            data["settings"]["firmware_linear_concurrency"] = state["limit"]
        return route.fulfill(response=response, json=data)

    def plan(route):
        engine = {} if state["limit"] is None else {
            "concurrency": {"requested": int(state["limit"]), "effective": 1, "reason": "canary"},
        }
        route.fulfill(json={
            "window": {"enabled": True, "start_utc_ms": 0, "timezone": "UTC"},
            "groups": [{"device_count": 3, "blocked_reason": None}, {"device_count": 2, "blocked_reason": None}],
            "curve": {"order": [0] * 5, "stages": [0], "planned": 1, "preset": "linear"},
            **engine,
        })

    page.route("**/api/settings", settings)
    page.route("**/api/firmware/plan-preview", plan)
    page.route("**/api/weather/status", lambda route: route.fulfill(json={"status": "ok"}))
    page.goto(manager.url)
    page.get_by_role("navigation", name="Main").get_by_role("button", name="Firmware").click()
    page.get_by_role("main").get_by_role("button", name=re.compile("^(Options|Schedule & safeguards)$")).click()
    return state


@pytest.mark.parametrize("console_page", BROWSER_SIZES, indirect=True)
@pytest.mark.parametrize("scheme", ["light", "dark"])
def test_linear_concurrency(manager, admin_client, console_page, scheme):
    import re

    from playwright.sync_api import expect

    page = console_page
    state = _concurrency_page(manager, admin_client, page, scheme, saved="7")
    main = page.get_by_role("main")
    dialog = page.get_by_role("dialog")
    region = main.get_by_role("region", name="Rollout concurrency")
    limit = main.get_by_role("spinbutton", name=re.compile("^Linear concurrency limit"))
    review = main.get_by_role("button", name="Review changes", exact=True)
    expect(limit).to_have_value("7")
    expect(region).to_contain_text("Requested 7")
    expect(region).to_contain_text("Nightly cap 5 radios")
    expect(region).to_contain_text("Effective limit 1")
    expect(region).to_contain_text("one radio at a time")
    expect(region).to_contain_text("a limit above 5 cannot enlarge it")
    expect(review).to_be_disabled()
    _check(page, "Linear concurrency")
    # Out-of-range and non-integer input blocks review; the engine report stays on the saved value.
    for bad in ("17", "0", "2.5", ""):
        limit.fill(bad)
        expect(region.get_by_role("status").filter(has_text="whole number from 1 to 16")).to_be_visible()
        expect(review).to_be_disabled()
    # A draft is not saved until reviewed; Cancel keeps it and writes nothing.
    limit.fill("4")
    expect(region).to_contain_text("Not saved")
    expect(region).to_contain_text("Requested 7")
    review.click()
    expect(dialog.get_by_text("Linear concurrency limit · 4")).to_be_visible()
    dialog.get_by_role("button", name="Cancel", exact=True).click()
    expect(dialog).not_to_be_visible()
    expect(limit).to_have_value("4")
    assert state["puts"] == []
    # Switching curves hides the draft and never sends it.
    main.get_by_role("button", name="Exponential", exact=True).click()
    expect(limit).to_have_count(0)
    expect(region).to_contain_text("Save the Exponential curve to see its limits")
    main.get_by_role("button", name="Linear", exact=True).click()
    expect(limit).to_have_value("4")
    main.get_by_role("button", name="All in window", exact=True).click()
    review.click()
    expect(dialog).to_contain_text("Rollout curve · All in window")
    expect(dialog).not_to_contain_text("Linear concurrency limit")
    dialog.get_by_role("button", name="Cancel", exact=True).click()
    main.get_by_role("button", name="Linear", exact=True).click()
    # Keyboard: the number field steps with the arrow keys.
    limit.focus()
    page.keyboard.press("ArrowDown")
    expect(limit).to_have_value("3")
    review.click()
    dialog.get_by_role("button", name="Save changes", exact=True).click()
    expect(dialog).not_to_be_visible()
    assert state["puts"] == [{"firmware_linear_concurrency": "3"}]
    expect(region).to_contain_text("Requested 3")
    expect(limit).to_have_value("3")
    expect(region).not_to_contain_text("cannot enlarge")
    _check(page, "Saved linear concurrency")


@pytest.mark.parametrize("console_page", BROWSER_SIZES, indirect=True)
def test_linear_concurrency_unavailable(manager, admin_client, console_page):
    import re

    from playwright.sync_api import expect

    page = console_page
    state = _concurrency_page(manager, admin_client, page, "light", saved=None)
    main = page.get_by_role("main")
    region = main.get_by_role("region", name="Rollout concurrency")
    expect(region).to_contain_text("One device at a time.")
    expect(region).to_contain_text("The engine reports no concurrency limit")
    expect(main.get_by_role("spinbutton", name=re.compile("^Linear concurrency limit"))).to_have_count(0)
    main.get_by_role("button", name="Exponential", exact=True).click()
    main.get_by_role("button", name="Review changes", exact=True).click()
    page.get_by_role("dialog").get_by_role("button", name="Save changes", exact=True).click()
    expect(page.get_by_role("dialog")).not_to_be_visible()
    assert state["puts"] == [{"firmware_rollout_curve": "exponential"}]
    _check(page, "Serial concurrency")
