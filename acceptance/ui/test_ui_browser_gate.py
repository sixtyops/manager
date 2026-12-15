"""Real headless-browser UI gate for SixtyOps Manager 2.0 (Playwright + axe-core).

Enforces deterministic browser-level invariants against the compiled Rust binary:
- Zero console errors, zero uncaught page errors, zero >= 400 HTTP responses across all tabs
- Zero WCAG 2.2 AA violations (axe-core) on desktop (1280x800) and mobile (390x844)
- Zero horizontal page overflow at 390px mobile viewport
- Real operator E2E flows using semantic locators (setup -> login -> recovery setup & verify ->
  create site -> onboard device -> switch tabs -> Global Stop modal & Escape dismissal)
"""

from __future__ import annotations

import os
from pathlib import Path

import pytest

playwright_sync = pytest.importorskip("playwright.sync_api")
axe_mod = pytest.importorskip("axe_playwright_python.sync_playwright")

sync_playwright = playwright_sync.sync_playwright
Axe = axe_mod.Axe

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
    reason="Python v1 does not serve the Rust v2 operator console.",
    issue="https://github.com/sixtyops/manager/issues/1303",
)
def test_ui_v2_browser_gate_e2e_a11y_and_responsive(manager, admin_password):
    console_errors: list[str] = []
    page_errors: list[str] = []
    http_errors: list[str] = []
    screenshot_dir = os.environ.get("MANAGER_UI_SCREENSHOT_DIR")

    with sync_playwright() as p:
        browser = _launch_browser(p)
        try:
            # bypass_csp enables axe-core script injection without weakening the app's real CSP.
            context = browser.new_context(
                viewport={"width": 1280, "height": 800},
                bypass_csp=True,
            )
            page = context.new_page()
            page.on(
                "console",
                lambda msg: console_errors.append(msg.text)
                if msg.type == "error"
                else None,
            )
            page.on("pageerror", lambda err: page_errors.append(str(err)))
            page.on(
                "response",
                lambda res: http_errors.append(f"{res.status} {res.url}")
                if res.status >= 400
                else None,
            )

            # 1. Setup -> Login flow using real browser forms and semantic locators.
            page.goto(f"{manager.url}/setup", wait_until="networkidle")
            # Styled auth pages: /static/v2.css loads unauthenticated with 200.
            css_resp = page.request.get(f"{manager.url}/static/v2.css")
            assert css_resp.status == 200, f"/static/v2.css returned {css_resp.status}"
            assert page.locator('link[rel="stylesheet"][href="/static/v2.css"]').count() == 1
            _assert_axe_clean(page, "styled /setup page")
            page.get_by_label("Your username").fill("alex.smith")
            page.get_by_label("New password").fill(admin_password)
            page.get_by_label("Confirm password").fill(admin_password)
            with page.expect_navigation(timeout=15000):
                page.get_by_role("button", name="Set password").click()
            assert page.url.endswith("/login"), f"Unexpected URL after setup: {page.url}; http={http_errors}; body={page.content()[:300]}"

            page.get_by_label("Username").fill("alex.smith")
            page.get_by_label("Password").fill(admin_password)
            with page.expect_navigation(timeout=15000):
                page.get_by_role("button", name="Sign in").click()
            assert page.url == f"{manager.url}/", f"Unexpected URL after login: {page.url}; http={http_errors}"
            page.wait_for_load_state("networkidle")

            # Wait for initial dashboard loads to settle.
            page.get_by_role("banner").get_by_text("alex.smith", exact=True).first.wait_for(timeout=10000)
            page.get_by_role("button", name="Create backup password").wait_for(timeout=10000)

            # 2. Recovery key setup & verification directly from the UI.
            page.get_by_role("button", name="Create backup password").click()
            recovery_key_el = page.locator("#recovery-key-value")
            recovery_key_el.wait_for(state="visible", timeout=10000)
            recovery_key = recovery_key_el.inner_text().strip()
            assert len(recovery_key) >= 16

            page.get_by_label("Paste backup password to confirm").fill(recovery_key)
            page.get_by_role("button", name="Confirm & unlock").click()
            page.locator("#recovery-panel").wait_for(state="hidden", timeout=10000)

            # 3. Onboard a radio with ONLY IP, username, and password through
            # the accessible <dialog>. Manager discovers the rest; the device
            # lands on the auto-created "Unassigned" site.
            page.get_by_role("button", name="Add radio").first.click()
            device_dialog = page.locator("#device-dialog")
            field_names = [
                device_dialog.locator("input, select").nth(i).get_attribute("name")
                for i in range(device_dialog.locator("input, select").count())
            ]
            assert field_names == ["ip", "username", "password"], (
                f"Add a radio modal must expose only ip/username/password, got {field_names}"
            )
            assert device_dialog.get_by_label("Radio model").count() == 0
            assert device_dialog.get_by_label("Manufacturer").count() == 0
            device_dialog.get_by_label("Radio IP address").fill("127.0.0.2")
            device_dialog.get_by_label("Radio login username").fill("admin")
            device_dialog.get_by_label("Radio login password").fill("bench-device-password")

            # Loopback tests cover both handshakes. Check the dialog and its
            # request payloads here without contacting a device.
            import json as _gate_json
            from playwright.sync_api import expect as pw_expect

            probed_fingerprint = "0123456789abcdef" * 4
            created_bodies: list[dict] = []

            def _mock_probe(route):
                request = _gate_json.loads(route.request.post_data or "{}")
                assert set(request) == {"ip"}
                ssh = request["ip"] == "127.0.0.1"
                route.fulfill(
                    status=200,
                    content_type="application/json",
                    body=_gate_json.dumps(
                        {
                            "ip": request["ip"],
                            "fingerprint": probed_fingerprint,
                            "pin_transport": "ssh" if ssh else "tls",
                            "port": 22 if ssh else 443,
                        }
                    ),
                )

            def _capture_create(route):
                created_bodies.append(_gate_json.loads(route.request.post_data or "{}"))
                route.continue_()

            page.route("**/api/devices/probe-tls*", _mock_probe)
            page.route("**/api/devices", _capture_create)
            address = device_dialog.get_by_label("Radio IP address")
            address.fill("127.0.0.1")
            device_dialog.get_by_role("button", name="Add radio").click()
            status = device_dialog.locator("#device-probe-status")
            pw_expect(status).to_contain_text("SSH host key for 127.0.0.1:22")
            pw_expect(device_dialog.get_by_role("button", name="Trust & connect")).to_be_visible()
            address.fill("127.0.0.2")
            pw_expect(device_dialog.locator("#device-trust-panel")).to_be_hidden()
            assert not created_bodies
            device_dialog.get_by_role("button", name="Add radio").click()
            device_dialog.locator("#device-trust-fingerprint").wait_for(
                state="visible", timeout=10000
            )
            pw_expect(status).to_contain_text("TLS certificate for 127.0.0.2:443")
            assert probed_fingerprint in device_dialog.locator(
                "#device-trust-fingerprint"
            ).inner_text()
            device_dialog.get_by_role("button", name="Trust & connect").click()
            device_dialog.wait_for(state="hidden", timeout=10000)
            assert created_bodies, "POST /api/devices was not sent"
            assert created_bodies[-1].get("approved_fingerprint") == probed_fingerprint
            assert created_bodies[-1].get("approved_endpoint") == {
                "ip": "127.0.0.2",
                "pin_transport": "tls",
                "port": 443,
            }
            page.unroute("**/api/devices/probe-tls*")
            page.unroute("**/api/devices")

            page.get_by_role("cell", name="127.0.0.2", exact=True).wait_for(timeout=10000)
            page.locator("#fleet-rows .site-row").filter(has_text="Unassigned").first.wait_for(timeout=10000)

            if screenshot_dir:
                out = Path(screenshot_dir)
                out.mkdir(parents=True, exist_ok=True)
                page.screenshot(path=str(out / "desktop-light-fleet.png"), full_page=True)

            # 4. Walk every tab and verify WCAG 2.2 AA (axe-core) in LIGHT mode.
            for tab_name in (
                "Overview",
                "Fleet",
                "Firmware & Rollouts",
                "Config Compliance",
                "Hardware YubiKey Arming",
                "Audit",
                "Settings",
            ):
                page.get_by_role("tab", name=tab_name).click()
                _assert_axe_clean(page, f"desktop light tab '{tab_name}'")

            # 4b. Verify AUTOMATIC DARK MODE passes WCAG 2.2 AA across all tabs!
            page.emulate_media(color_scheme="dark")
            for tab_name in (
                "Overview",
                "Fleet",
                "Firmware & Rollouts",
                "Config Compliance",
                "Hardware YubiKey Arming",
                "Audit",
                "Settings",
            ):
                page.get_by_role("tab", name=tab_name).click()
                _assert_axe_clean(page, f"desktop dark tab '{tab_name}'")
                if screenshot_dir and tab_name == "Fleet":
                    page.screenshot(path=str(Path(screenshot_dir) / "desktop-dark-fleet.png"), full_page=True)
            page.emulate_media(color_scheme="light")

            # 4b2. A pending-fingerprint radio renders "needs trust" (never
            # red offline) with the Trust button and a trust count of 1.
            import json as _json

            def _mock_pending(route):
                body = {
                    "sites": [
                        {
                            "id": 91,
                            "name": "Lab Bench A",
                            "location": None,
                            "latitude": None,
                            "longitude": None,
                            "aps": [
                                {
                                    "id": 9902,
                                    "ip": "127.0.0.3",
                                    "site_id": 91,
                                    "vendor": "unknown",
                                    "model": "unknown",
                                    "role": "ap",
                                    "parent_device_id": None,
                                    "status": "offline",
                                    "last_seen_at": None,
                                    "last_seen": None,
                                    "last_error": "trust_pending",
                                    "firmware_version": None,
                                    "observed_snmp_location": None,
                                    "snmp_location_mismatch": False,
                                    "pending_fingerprint": "ab" * 32,
                                    "pin_transport": "tls",
                                    "pinned": False,
                                    "cpes": [],
                                }
                            ],
                            "unlinked_cpes": [],
                            "switches": [],
                        }
                    ],
                    "total_aps": 1,
                    "total_cpes": 0,
                    "total_switches": 0,
                    "overall_health": {"green": 0, "yellow": 1, "red": 0},
                    "last_updated": "2026-01-01T00:00:00Z",
                    "climate": None,
                }
                route.fulfill(status=200, content_type="application/json", body=_json.dumps(body))

            page.route("**/api/topology*", _mock_pending)
            page.reload(wait_until="domcontentloaded")
            page.locator("#fleet-rows .pill.warning", has_text="needs trust").first.wait_for(timeout=10000)
            page.get_by_role("button", name="Trust this radio").wait_for(timeout=10000)
            assert page.locator("#kpi-pins").inner_text().strip() == "1"
            # Collapsible site hierarchy header renders for the topology site.
            page.get_by_role("button", name="Collapse site Lab Bench A").wait_for(timeout=10000)
            page.locator("#fleet-rows").get_by_text("Lab Bench A").first.wait_for(timeout=10000)
            _assert_axe_clean(page, "desktop light pending-trust Fleet")
            page.get_by_role("button", name="Trust this radio").click()
            pw_expect(page.locator("#confirm-message")).to_contain_text(
                "TLS certificate for 127.0.0.3:443"
            )
            pw_expect(page.locator("#confirm-message")).to_contain_text("ab" * 32)
            page.locator("#confirm-cancel").click()

            # Secondary row actions sit in one overflow menu per row.
            page.get_by_role("button", name="More actions for 127.0.0.3").click()
            row_menu = page.locator("#row-menu")
            pw_expect(row_menu).to_be_visible()
            row_menu.get_by_role("button", name="Edit").click()
            pw_expect(row_menu).to_be_hidden()
            edit_dialog = page.locator("#edit-device-dialog")
            pw_expect(edit_dialog).to_be_visible()
            pw_expect(edit_dialog.locator('[name=ip]')).to_have_value("127.0.0.3")
            edit_dialog.get_by_role("button", name="Cancel").click()
            pw_expect(edit_dialog).to_be_hidden()
            page.unroute("**/api/topology*")

            # 4b3. HTTPS-disabled radio: fleet row badge + HTTP login link,
            # and the Add radio modal banner on a stubbed 502 probe-tls
            # response. The modal closes/resets cleanly afterwards.
            def _mock_https_off(route):
                body = {
                    "sites": [
                        {
                            "id": 91,
                            "name": "Lab Bench A",
                            "location": None,
                            "latitude": None,
                            "longitude": None,
                            "aps": [
                                {
                                    "id": 9904,
                                    "ip": "127.0.0.4",
                                    "site_id": 91,
                                    "vendor": "cambium",
                                    "model": "ePMP",
                                    "role": "ap",
                                    "parent_device_id": None,
                                    "status": "offline",
                                    "measured_status": "offline",
                                    "last_seen_at": None,
                                    "last_seen": None,
                                    "last_error": "https_disabled",
                                    "firmware_version": None,
                                    "observed_snmp_location": None,
                                    "snmp_location_mismatch": False,
                                    "pending_fingerprint": None,
                                    "pinned": False,
                                    "cpes": [],
                                }
                            ],
                            "unlinked_cpes": [],
                            "switches": [],
                        }
                    ],
                    "total_aps": 1,
                    "total_cpes": 0,
                    "total_switches": 0,
                    "overall_health": {"green": 0, "yellow": 1, "red": 0},
                    "last_updated": "2026-01-01T00:00:00Z",
                    "climate": None,
                }
                route.fulfill(status=200, content_type="application/json", body=_json.dumps(body))

            page.route("**/api/topology*", _mock_https_off)
            page.reload(wait_until="domcontentloaded")
            pw_expect(page.locator("#fleet-rows .pill.https-off")).to_contain_text("HTTPS off")
            fleet_http_link = page.locator(
                '#fleet-rows a.https-off-action[href="http://127.0.0.4/"]'
            )
            pw_expect(fleet_http_link).to_be_visible()
            pw_expect(fleet_http_link).to_contain_text("Open HTTP login")
            assert fleet_http_link.get_attribute("target") == "_blank"
            assert fleet_http_link.get_attribute("rel") == "noopener noreferrer"
            _assert_axe_clean(page, "desktop light HTTPS-off Fleet")
            page.emulate_media(color_scheme="dark")
            _assert_axe_clean(page, "desktop dark HTTPS-off Fleet")
            page.emulate_media(color_scheme="light")
            page.unroute("**/api/topology*")
            page.reload(wait_until="domcontentloaded")
            page.get_by_role("cell", name="127.0.0.2", exact=True).wait_for(timeout=10000)

            def _mock_probe_https_disabled(route):
                route.fulfill(
                    status=502,
                    content_type="application/json",
                    body=_json.dumps(
                        {
                            "code": "https_disabled",
                            "http_reachable": True,
                            "ip": "127.0.0.4",
                            "detail": "HTTPS (port 443) is disabled on this device, "
                            "but HTTP (port 80) is responding.",
                        }
                    ),
                )

            page.route("**/api/devices/probe-tls*", _mock_probe_https_disabled)
            page.get_by_role("button", name="Add radio").first.click()
            pw_expect(device_dialog).to_be_visible()
            device_dialog.get_by_label("Radio IP address").fill("127.0.0.4")
            device_dialog.get_by_label("Radio login username").fill("admin")
            device_dialog.get_by_label("Radio login password").fill("bench-device-password")
            pre_stub_console = len(console_errors)
            device_dialog.get_by_role("button", name="Add radio").click()
            banner = page.locator('#device-https-disabled[role="alert"]')
            pw_expect(banner).to_be_visible()
            pw_expect(banner).to_contain_text("HTTPS is turned off on this radio")
            modal_http_link = page.locator("#device-http-login")
            pw_expect(modal_http_link).to_be_visible()
            assert modal_http_link.get_attribute("href") == "http://127.0.0.4/"
            assert modal_http_link.get_attribute("target") == "_blank"
            assert modal_http_link.get_attribute("rel") == "noopener noreferrer"
            _assert_axe_clean(page, "desktop light HTTPS-off Add radio banner")
            page.emulate_media(color_scheme="dark")
            _assert_axe_clean(page, "desktop dark HTTPS-off Add radio banner")
            page.emulate_media(color_scheme="light")
            device_dialog.get_by_role("button", name="Cancel").click()
            pw_expect(device_dialog).to_be_hidden()
            page.unroute("**/api/devices/probe-tls*")
            # The stubbed 502 above is intentional test data, not a real
            # server error; drop only that entry from the error ledger.
            http_errors[:] = [e for e in http_errors if "/api/devices/probe-tls" not in e]
            for _idx in range(pre_stub_console, len(console_errors)):
                if "status of 502 (Bad Gateway)" in console_errors[_idx]:
                    del console_errors[_idx]
                    break

            # 4b4. Reachable-but-not-manageable radios are NOT offline:
            # invalid_tls renders "TLS cert rejected" and
            # authentication_failed renders "Auth failed"; both are hidden
            # from the truly-Offline KPI/filter, and the Not manageable
            # chip shows only them. A certificate_changed radio with a
            # pending fingerprint belongs to Needs trust instead: it
            # renders "Cert changed" with an actionable Trust button, and
            # axe scans that pill and button in both themes.
            def _nm_device(dev_id, ip, status, measured, last_error, pending_fingerprint=None):
                return {
                    "id": dev_id,
                    "ip": ip,
                    "site_id": 91,
                    "vendor": "tachyon",
                    "model": "TNA-301",
                    "role": "ap",
                    "parent_device_id": None,
                    "status": status,
                    "measured_status": measured,
                    "last_seen_at": None,
                    "last_seen": None,
                    "last_error": last_error,
                    "firmware_version": None,
                    "observed_snmp_location": None,
                    "snmp_location_mismatch": False,
                    "pending_fingerprint": pending_fingerprint,
                    "pinned": True,
                    "cpes": [],
                }

            def _mock_not_manageable(route):
                body = {
                    "sites": [
                        {
                            "id": 91,
                            "name": "Lab Bench A",
                            "location": None,
                            "latitude": None,
                            "longitude": None,
                            "aps": [
                                _nm_device(9906, "127.0.0.6", "offline", "offline", "invalid_tls"),
                                _nm_device(9907, "127.0.0.7", "offline", "offline", "authentication_failed"),
                                _nm_device(9908, "127.0.0.8", "online", "online", None),
                                _nm_device(9909, "127.0.0.9", "offline", "offline", "deadline"),
                                _nm_device(
                                    9910, "127.0.0.10", "offline", "offline",
                                    "certificate_changed",
                                    pending_fingerprint=(
                                        "aa:bb:cc:dd:ee:ff:00:11:22:33:44:55:"
                                        "66:77:88:99:aa:bb:cc:dd:ee:ff:00:11:"
                                        "22:33:44:55:66:77:88:99"
                                    ),
                                ),
                            ],
                            "unlinked_cpes": [],
                            "switches": [],
                        }
                    ],
                    "total_aps": 5,
                    "total_cpes": 0,
                    "total_switches": 0,
                    "overall_health": {"green": 1, "yellow": 3, "red": 1},
                    "last_updated": "2026-01-01T00:00:00Z",
                    "climate": None,
                }
                route.fulfill(status=200, content_type="application/json", body=_json.dumps(body))

            page.route("**/api/topology*", _mock_not_manageable)
            page.reload(wait_until="domcontentloaded")
            tls_row = page.locator("#fleet-rows tr", has_text="127.0.0.6")
            auth_row = page.locator("#fleet-rows tr", has_text="127.0.0.7")
            cert_row = page.locator("#fleet-rows tr", has_text="127.0.0.10")
            pw_expect(tls_row.locator(".pill.not-manageable")).to_contain_text("TLS cert rejected")
            pw_expect(auth_row.locator(".pill.not-manageable")).to_contain_text("Auth failed")
            pw_expect(cert_row.locator(".pill.cert-changed")).to_contain_text("Cert changed")
            pw_expect(tls_row.locator(".pill.offline")).to_have_count(0)
            pw_expect(auth_row.locator(".pill.offline")).to_have_count(0)
            pw_expect(cert_row.locator(".pill.offline")).to_have_count(0)
            pw_expect(cert_row.locator(".pill.not-manageable")).to_have_count(0)
            pw_expect(cert_row.get_by_role("button", name="Trust this radio")).to_be_visible()
            assert "TLS certificate was rejected" in (
                tls_row.locator(".pill.not-manageable").get_attribute("title") or ""
            )
            assert "Manager login failed" in (
                auth_row.locator(".pill.not-manageable").get_attribute("title") or ""
            )
            assert "trust it again" in (
                cert_row.locator(".pill.cert-changed").get_attribute("title") or ""
            )
            assert page.locator("#kpi-online").inner_text().strip() == "1 / 5"
            assert page.locator("#kpi-not-manageable").inner_text().strip() == "2"
            assert page.locator("#kpi-offline").inner_text().strip() == "1"
            assert page.locator("#kpi-pins").inner_text().strip() == "1"
            assert page.locator("#chip-count-not_manageable").inner_text().strip() == "2"
            assert page.locator("#chip-count-offline").inner_text().strip() == "1"
            assert page.locator("#chip-count-pending_pin").inner_text().strip() == "1"
            page.locator('[data-fleet-chip="not_manageable"]').click()
            pw_expect(page.get_by_role("cell", name="127.0.0.6", exact=True)).to_be_visible()
            pw_expect(page.get_by_role("cell", name="127.0.0.7", exact=True)).to_be_visible()
            pw_expect(page.get_by_role("cell", name="127.0.0.8", exact=True)).to_be_hidden()
            pw_expect(page.get_by_role("cell", name="127.0.0.9", exact=True)).to_be_hidden()
            pw_expect(page.get_by_role("cell", name="127.0.0.10", exact=True)).to_be_hidden()
            _assert_axe_clean(page, "desktop light Not manageable Fleet")
            page.emulate_media(color_scheme="dark")
            _assert_axe_clean(page, "desktop dark Not manageable Fleet")
            page.emulate_media(color_scheme="light")
            # The cert-changed row lives in Needs trust: scan its pill and
            # Trust button with axe in both themes.
            page.locator('[data-fleet-chip="pending_pin"]').click()
            pw_expect(page.get_by_role("cell", name="127.0.0.10", exact=True)).to_be_visible()
            pw_expect(page.get_by_role("cell", name="127.0.0.6", exact=True)).to_be_hidden()
            pw_expect(cert_row.locator(".pill.cert-changed")).to_be_visible()
            pw_expect(cert_row.get_by_role("button", name="Trust this radio")).to_be_visible()
            _assert_axe_clean(page, "desktop light Cert changed Fleet")
            page.emulate_media(color_scheme="dark")
            _assert_axe_clean(page, "desktop dark Cert changed Fleet")
            page.emulate_media(color_scheme="light")
            page.locator('[data-fleet-chip="not_manageable"]').click()
            page.set_viewport_size({"width": 390, "height": 844})
            page.wait_for_timeout(150)
            nm_overflow = page.evaluate(
                "() => document.documentElement.scrollWidth - window.innerWidth"
            )
            assert nm_overflow <= 0, f"Mobile Not manageable overflow detected: {nm_overflow}px"
            _assert_axe_clean(page, "mobile 390x844 Not manageable Fleet")
            page.set_viewport_size({"width": 1280, "height": 800})
            page.locator('[data-fleet-chip="all"]').click()
            page.unroute("**/api/topology*")
            page.reload(wait_until="domcontentloaded")
            page.get_by_role("cell", name="127.0.0.2", exact=True).wait_for(timeout=10000)

            # 4c. SNMP location mismatch badge + YubiKey-routed fix action, in
            # both themes. The fleet API is stubbed for this render check only;
            # live state returns after unroute + reload.
            import json as _json

            def _mock_fleet(route):
                ap = {
                    "id": 9901,
                    "ip": "127.0.0.2",
                    "site_id": 91,
                    "vendor": "tachyon",
                    "model": "TNA-301",
                    "role": "ap",
                    "parent_device_id": None,
                    "status": "online",
                    "measured_status": "online",
                    "last_seen_at": None,
                    "last_seen": None,
                    "firmware_version": "1.0",
                    "observed_snmp_location": "Radio Tower TX",
                    "snmp_location_mismatch": True,
                    "pending_fingerprint": None,
                    "pinned": True,
                }
                cpe = {
                    "id": 9903,
                    "ip": "127.0.0.5",
                    "site_id": 91,
                    "vendor": "tachyon",
                    "model": "TNA-302",
                    "role": "cpe",
                    "parent_device_id": 9901,
                    "status": "online",
                    "measured_status": "online",
                    "last_seen_at": None,
                    "last_seen": None,
                    "firmware_version": "1.0",
                    "observed_snmp_location": None,
                    "snmp_location_mismatch": False,
                    "pending_fingerprint": None,
                    "pinned": True,
                }
                ap["cpes"] = [cpe]
                body = {
                    "sites": [
                        {
                            "id": 91,
                            "name": "Lab Bench A",
                            "location": None,
                            "latitude": None,
                            "longitude": None,
                            "aps": [ap],
                            "unlinked_cpes": [],
                            "switches": [],
                        }
                    ],
                    "total_aps": 1,
                    "total_cpes": 1,
                    "total_switches": 0,
                    "overall_health": {"green": 2, "yellow": 0, "red": 0},
                    "last_updated": "2026-01-01T00:00:00Z",
                    "climate": None,
                }
                route.fulfill(status=200, content_type="application/json", body=_json.dumps(body))

            page.route("**/api/topology*", _mock_fleet)
            page.reload(wait_until="domcontentloaded")
            # Hierarchy: the child CPE renders under its AP, and collapsing
            # the site hides it until the site is expanded again.
            page.get_by_role("cell", name="127.0.0.5", exact=True).wait_for(timeout=10000)
            ap_ip = page.get_by_role("link", name="127.0.0.2", exact=True)
            cpe_ip = page.get_by_role("link", name="127.0.0.5", exact=True)
            assert ap_ip.get_attribute("href") == "http://127.0.0.2/"
            assert cpe_ip.get_attribute("href") == "http://127.0.0.5/"
            assert ap_ip.get_attribute("target") == "_blank"
            assert cpe_ip.get_attribute("target") == "_blank"
            assert ap_ip.get_attribute("rel") == "noopener noreferrer"
            assert cpe_ip.get_attribute("rel") == "noopener noreferrer"
            ap_row = page.locator("#fleet-rows tr.level-1").filter(has=ap_ip)
            cpe_row = page.locator("#fleet-rows tr.level-2").filter(has=cpe_ip)
            pw_expect(ap_row).to_contain_text("1 CPE")
            assert cpe_row.count() == 1
            assert "level-2" in (cpe_row.get_attribute("class") or "")
            if screenshot_dir:
                screenshot_path = Path(screenshot_dir)
                screenshot_path.mkdir(parents=True, exist_ok=True)
                page.set_viewport_size({"width": 1440, "height": 900})
                page.screenshot(path=str(screenshot_path / "fleet-1440.png"), full_page=True)
                page.set_viewport_size({"width": 375, "height": 812})
                page.screenshot(path=str(screenshot_path / "fleet-375.png"), full_page=True)
                page.set_viewport_size({"width": 1280, "height": 800})
            context.route(
                "http://127.0.0.2/**",
                lambda route: route.fulfill(
                    status=200, content_type="text/plain", body="Radio UI test page"
                ),
            )
            with page.expect_popup() as ap_popup:
                ap_ip.click()
            assert ap_popup.value.url == "http://127.0.0.2/"
            ap_popup.value.close()
            context.unroute("http://127.0.0.2/**")
            pw_expect(ap_row.get_by_role("button", name="Collapse CPEs for 127.0.0.2")).to_have_attribute(
                "aria-expanded", "true"
            )
            page.get_by_role("button", name="Collapse site Lab Bench A").click()
            pw_expect(page.get_by_role("cell", name="127.0.0.5", exact=True)).to_be_hidden()
            page.get_by_role("button", name="Expand site Lab Bench A").click()
            page.get_by_role("cell", name="127.0.0.5", exact=True).wait_for(timeout=10000)
            page.get_by_text(
                'Radio says "Radio Tower TX" · Site expects "Lab Bench A"'
            ).wait_for(timeout=10000)
            page.get_by_role("button", name="Fix SNMP location").wait_for(timeout=10000)
            page.get_by_role("button", name="Use radio's site").wait_for(timeout=10000)
            _assert_axe_clean(page, "desktop light SNMP mismatch Fleet")
            page.emulate_media(color_scheme="dark")
            _assert_axe_clean(page, "desktop dark SNMP mismatch Fleet")
            page.emulate_media(color_scheme="light")

            # Staging "Fix SNMP location" must populate the YubiKey arming
            # form with the exact staged plan digest and window. The stage
            # endpoint is stubbed for this flow only; the Rust unit tests
            # verify the real queue/admission/stage rows behind it.
            staged_digest = "0123456789abcdef" * 4

            def _mock_stage(route):
                route.fulfill(
                    status=201,
                    content_type="application/json",
                    body=_json.dumps(
                        {
                            "job_id": 7712,
                            "plan_digest": staged_digest,
                            "window_key": "2026-01-15",
                            "device_id": 9901,
                            "target_location": "Lab Bench A",
                            "observed_location": "Radio Tower TX",
                        }
                    ),
                )

            page.route("**/snmp-location/stage*", _mock_stage)
            page.get_by_role("button", name="Fix SNMP location").click()
            page.get_by_role("button", name="Review arming").click()

            plan_digest_input = page.locator('#arm-work [name=plan_digest]')
            pw_expect(plan_digest_input).to_have_value(staged_digest)
            pw_expect(page.locator('#arm-work [name=window_key]')).to_have_value('2026-01-15')
            arm_summary = page.locator("#arm-summary").inner_text()
            assert "Job #7712" in arm_summary, arm_summary
            assert "Lab Bench A" in arm_summary, arm_summary
            _assert_axe_clean(page, "desktop light SNMP staged arming")
            page.emulate_media(color_scheme="dark")
            _assert_axe_clean(page, "desktop dark SNMP staged arming")
            page.emulate_media(color_scheme="light")
            page.unroute("**/snmp-location/stage*")
            page.unroute("**/api/topology*")
            page.reload(wait_until="domcontentloaded")
            page.get_by_role("cell", name="127.0.0.2", exact=True).wait_for(timeout=10000)

            # 4d. View backed-up config modal: history, latest, and diff render
            # cleanly and the dialog closes via Close button and via Escape.
            # The configs endpoints are stubbed for this render check only.
            page.get_by_role("tab", name="Fleet").click()

            config_diff_urls: list[str] = []

            def _mock_configs(route):
                url = route.request.url
                if "/diff" in url:
                    config_diff_urls.append(url)
                if "/latest" in url:
                    body = {
                        "id": 2,
                        "captured_at": 1767225600000,
                        "ip": "127.0.0.2",
                        "config_json": {"ntp": "time.example.com"},
                    }
                elif "/diff" in url:
                    body = {
                        "identical": False,
                        "diff_lines": ["- /ntp: old.example.com", "+ /ntp: time.example.com"],
                    }
                else:
                    body = {
                        "history": [
                            {"id": 2, "captured_at": 1767225600000, "config_hash": "bbb"},
                            {"id": 1, "captured_at": 1767139200000, "config_hash": "aaa"},
                        ]
                    }
                route.fulfill(status=200, content_type="application/json", body=_json.dumps(body))

            page.route("**/api/configs/**", _mock_configs)
            page.get_by_role("button", name="View config").first.click()
            pw_expect(page.locator("#config-view-dialog")).to_be_visible()
            pw_expect(page.locator("#config-view-latest")).to_contain_text("time.example.com")
            pw_expect(page.locator("#config-view-diff")).to_contain_text("/ntp")
            # 2-snapshot picker: A defaults to oldest, B to newest, and the
            # diff renders colorized addition and removal lines.
            pw_expect(page.locator("#config-view-diff-controls")).to_be_visible()
            pw_expect(page.locator("#config-diff-a")).to_have_value("1")
            pw_expect(page.locator("#config-diff-b")).to_have_value("2")
            pw_expect(page.locator("#config-view-diff .diff-add")).to_contain_text("time.example.com")
            pw_expect(page.locator("#config-view-diff .diff-remove")).to_contain_text("old.example.com")
            with page.expect_response(
                lambda r: "/diff" in r.url and "a=2" in r.url and "b=2" in r.url,
                timeout=10000,
            ):
                page.locator("#config-diff-a").select_option("2")
            pw_expect(page.locator("#config-view-diff .diff-add")).to_contain_text("time.example.com")
            with page.expect_response(
                lambda r: "/diff" in r.url and "a=2" in r.url and "b=1" in r.url,
                timeout=10000,
            ):
                page.locator("#config-diff-b").select_option("1")
            pw_expect(page.locator("#config-view-diff")).to_contain_text("/ntp")
            from urllib.parse import parse_qs, urlparse

            diff_params = [
                parse_qs(urlparse(u).query) for u in config_diff_urls
            ]
            assert any(
                p.get("a") == ["2"] and p.get("b") == ["1"] for p in diff_params
            ), f"changing diff selectors did not fire /diff with a=2&b=1: {config_diff_urls}"
            page.locator("#config-view-close").click()
            pw_expect(page.locator("#config-view-dialog")).to_be_hidden()
            page.get_by_role("button", name="View config").first.click()
            pw_expect(page.locator("#config-view-dialog")).to_be_visible()
            pw_expect(page.locator("#config-view-diff")).to_contain_text("/ntp")
            page.keyboard.press("Escape")
            pw_expect(page.locator("#config-view-dialog")).to_be_hidden()
            page.unroute("**/api/configs/**")

            # 4e. Firmware Rollouts tab: the automatic-rollout hero, target
            # strip, and rollout list show first. The manual upload, approval,
            # and rollout forms sit in the Advanced disclosure.
            import json as _fw_json

            hero_preview = {
                "window": {
                    "enabled": True,
                    "window_key": "sched:2026-12-15T03:00..04:00@America/Chicago",
                    "start_utc_ms": 1765789200000,
                    "window_end_utc_ms": 1765792800000,
                    "cutoff_utc_ms": 1765791900000,
                    "timezone": "America/Chicago",
                },
                "rollout": None,
                "groups": [
                    {"kind": "cpe", "vendor": "tachyon", "family": "tna-30x", "model": "TNA-301",
                     "running_version": "1.12.3", "target_version": "1.15.2", "device_count": 4,
                     "canary": True, "blocked_reason": None},
                    {"kind": "ap", "vendor": "tachyon", "family": "tna-30x", "model": "TNA-303L",
                     "running_version": "1.12.3", "target_version": "1.15.2", "device_count": 1,
                     "canary": False, "blocked_reason": "No approved firmware for 1.12.3"},
                ],
            }
            hero_releases = {
                "last_checked_at": 1765700000,
                "families": [
                    {"vendor": "tachyon", "family": "tna-30x", "label": "Tachyon TNA-30x",
                     "models": ["TNA-301", "TNA-302", "TNA-303L"],
                     "target": {"version": "1.15.2", "sha256": "b" * 64, "pinned": False},
                     "latest_stable": {"version": "1.15.2", "sha256": "b" * 64},
                     "releases": [
                         {"version": "1.15.3.56001", "sha256": "d" * 64, "channel": "stable", "downloaded": False},
                         {"version": "1.15.2", "sha256": "b" * 64, "channel": "stable", "downloaded": True},
                         {"version": "1.15.0", "sha256": "c" * 64, "channel": "stable", "downloaded": True},
                     ]},
                ],
            }

            def _fw_stub(body):
                return lambda route: route.fulfill(
                    status=200, content_type="application/json", body=_fw_json.dumps(body)
                )

            page.route("**/api/firmware/next-window*", _fw_stub(hero_preview["window"]))
            page.route("**/api/firmware/plan-preview*", _fw_stub(hero_preview))
            page.route("**/api/firmware/releases*", _fw_stub(hero_releases))
            page.get_by_role("tab", name="Firmware & Rollouts").click()
            pw_expect(page.locator("#hero-window")).to_contain_text("03:00–04:00")
            pw_expect(page.locator("#hero-groups")).to_contain_text("Canary")
            pw_expect(page.get_by_role("button", name="Touch YubiKey to arm")).to_be_enabled()
            pw_expect(page.locator("#firmware-targets")).to_contain_text("Tachyon TNA-30x")
            pw_expect(page.locator('#firmware-targets option[value="1.15.3.56001"]')).to_be_disabled()
            pw_expect(page.locator("#rollout-list")).to_be_visible()
            pw_expect(page.locator("#firmware-dropzone")).to_be_hidden()
            page.locator("#firmware-advanced > summary").click()
            pw_expect(page.locator("#rollout-site-filter")).to_be_visible()
            window_mode = page.get_by_role("combobox", name="Window", exact=True)
            manual_date = page.get_by_label("Maintenance window date")
            pw_expect(page.get_by_text("Next window:", exact=False)).to_contain_text("03:00")
            pw_expect(window_mode).to_have_value("scheduled")
            pw_expect(manual_date).to_be_hidden()
            window_mode.select_option("manual")
            pw_expect(manual_date).to_be_enabled()
            window_mode.select_option("scheduled")
            pw_expect(manual_date).to_be_hidden()
            pw_expect(page.locator("#rollout-devices input[type=checkbox]").first).to_be_visible()
            pw_expect(page.locator("#rollout-list")).to_be_visible()
            pw_expect(page.locator("#firmware-dropzone")).to_be_visible()
            pw_expect(page.locator("#firmware-catalog")).to_be_visible()
            _assert_axe_clean(page, "desktop light Firmware & Rollouts dropzone catalog")
            page.emulate_media(color_scheme="dark")
            _assert_axe_clean(page, "desktop dark Firmware & Rollouts dropzone catalog")
            page.emulate_media(color_scheme="light")

            # Stubbed catalog render + Use in approval (isolated, then unroute).
            # The stub is installed BEFORE the mobile check so that check
            # genuinely audits rendered catalog rows, pills, and buttons.
            catalog_sha = "a" * 64
            page.route(
                "**/api/firmware/artifacts*",
                lambda route: route.fulfill(
                    status=200,
                    content_type="application/json",
                    body=_fw_json.dumps(
                        {
                            "artifacts": [
                                {
                                    "sha256": catalog_sha,
                                    "filename": "tna-30x.bin",
                                    "size_bytes": 4404019,
                                    "uploaded_at": 1700000000,
                                    "uploaded_by": "alex.smith",
                                    "approvals": [
                                        {
                                            "vendor": "tachyon",
                                            "model": "TNA-301",
                                            "running_version": "1.0",
                                            "target_version": "1.15.2",
                                            "approved_at": 1700000100,
                                        }
                                    ],
                                }
                            ]
                        }
                    ),
                ),
            )
            try:
                page.get_by_role("tab", name="Fleet").click()
                page.get_by_role("tab", name="Firmware & Rollouts").click()
                pw_expect(page.locator("#firmware-catalog")).to_contain_text("tna-30x.bin")
                page.set_viewport_size({"width": 390, "height": 844})
                page.wait_for_timeout(150)
                mobile_fw_overflow = page.evaluate(
                    "() => document.documentElement.scrollWidth - window.innerWidth"
                )
                assert mobile_fw_overflow <= 0, f"Mobile Firmware overflow detected: {mobile_fw_overflow}px"
                _assert_axe_clean(page, "mobile 390x844 Firmware & Rollouts")
            finally:
                page.set_viewport_size({"width": 1280, "height": 800})
                page.emulate_media(color_scheme="light")
            pw_expect(page.locator("#firmware-catalog")).to_contain_text("aaaa")
            pw_expect(page.locator("#firmware-catalog")).to_contain_text(
                "Approved: tachyon TNA-301"
            )
            page.locator("#firmware-catalog").get_by_role(
                "button", name="Use in approval: tna-30x.bin"
            ).first.click()
            pw_expect(page.locator("#firmware-approve [name=sha256]")).to_have_value(catalog_sha)
            page.unroute("**/api/firmware/artifacts*")

            # Resume sends a resume_key. The server rejects an empty body with 422.
            held_rollout = {"rollouts": [{"id": 7, "status": "held", "window_key": "2026-12-15",
                                          "scheduled": False, "members": []}]}
            resume_bodies = []

            def _capture_resume(route):
                resume_bodies.append(_fw_json.loads(route.request.post_data or "{}"))
                route.fulfill(status=200, content_type="application/json",
                              body=_fw_json.dumps({"id": 7, "status": "running"}))

            page.route("**/api/firmware/rollouts", _fw_stub(held_rollout))
            page.route("**/api/firmware/rollouts/7/resume", _capture_resume)
            page.get_by_role("tab", name="Fleet").click()
            page.get_by_role("tab", name="Firmware & Rollouts").click()
            page.locator("#rollout-list").get_by_role("button", name="Resume").click()
            pw_expect(page.locator("#notice")).to_contain_text("Rollout #7 resumed")
            assert len(resume_bodies) == 1, resume_bodies
            assert set(resume_bodies[0]) == {"resume_key"}, resume_bodies
            assert resume_bodies[0]["resume_key"].startswith("rollout-7-"), resume_bodies
            page.unroute("**/api/firmware/rollouts/7/resume")
            page.unroute("**/api/firmware/rollouts")
            page.unroute("**/api/firmware/next-window*")
            page.unroute("**/api/firmware/plan-preview*")
            page.unroute("**/api/firmware/releases*")

            # Reload against the real endpoint and wait for the artifacts
            # response inside expect_response, so no fetch is left racing
            # the reload and aborted.
            with page.expect_response(
                lambda r: "/api/firmware/artifacts" in r.url and r.status == 200,
                timeout=10000,
            ):
                page.reload(wait_until="networkidle")
                page.get_by_role("tab", name="Firmware & Rollouts").click()
            page.locator("#firmware-advanced > summary").click()
            pw_expect(page.locator("#firmware-catalog-list")).to_be_visible()
            pw_expect(page.locator("#rollout-devices input[type=checkbox]").first).to_be_visible()
            pw_expect(page.locator("#rollout-list")).to_be_visible()

            # 4f. Config Compliance tab: target selector switches with scope
            # level and the canonical ntp/syslog fields hold values.
            page.get_by_role("tab", name="Config Compliance").click()
            pw_expect(page.locator("#config-target")).to_be_visible()
            page.locator('#config-preview [name=ntp]').fill("time.example.com")
            pw_expect(page.locator('#config-preview [name=ntp]')).to_have_value("time.example.com")
            page.locator('#config-preview [name=syslog]').fill("192.0.2.20")
            pw_expect(page.locator('#config-preview [name=syslog]')).to_have_value("192.0.2.20")
            page.locator('#config-preview [name=level]').select_option("global")
            pw_expect(page.locator("#config-target-wrap")).to_be_hidden()
            page.locator('#config-preview [name=level]').select_option("site")
            pw_expect(page.locator("#config-target")).to_be_visible()
            _assert_axe_clean(page, "desktop light Config Compliance selectors")
            page.emulate_media(color_scheme="dark")
            _assert_axe_clean(page, "desktop dark Config Compliance selectors")
            page.emulate_media(color_scheme="light")

            # 4g. Settings tab: real GET/PUT round-trip persists across
            # reload, and the admin creates a second human user, then
            # disables and re-enables them via PATCH /api/users/{id}.
            page.get_by_role("tab", name="Settings").click()
            pw_expect(page.locator("#settings-form [name=poller_concurrency]")).to_have_value("48")
            pw_expect(page.locator("#users-card")).to_be_visible()
            pw_expect(page.locator("#users-rows")).to_contain_text("alex.smith")
            beta_toggle = page.locator("#settings-form [name=firmware_beta_enabled]")
            beta_target = not beta_toggle.is_checked()
            beta_toggle.set_checked(beta_target)
            page.get_by_role("button", name="Save settings").click()
            pw_expect(page.locator("#settings-message")).to_contain_text("Settings saved.")
            page.reload(wait_until="networkidle")
            page.get_by_role("tab", name="Settings").click()
            beta_after = page.locator("#settings-form [name=firmware_beta_enabled]")
            if beta_target:
                pw_expect(beta_after).to_be_checked()
            else:
                pw_expect(beta_after).not_to_be_checked()

            page.locator("#create-username").fill("jordan.lee")
            page.locator("#create-role").select_option("operator")
            page.locator("#create-password").fill("jordan-lee-browser-gate-password")
            page.get_by_role("button", name="Create user").click()
            user_row = page.locator("#users-rows tr", has_text="jordan.lee")
            pw_expect(user_row).to_be_visible()
            pw_expect(page.locator("#create-password")).to_have_value("")
            pw_expect(user_row.locator("select")).to_have_value("operator")
            pw_expect(user_row.get_by_text("Active", exact=True)).to_be_visible()
            user_row.get_by_role("button", name="Disable jordan.lee").click()
            pw_expect(user_row.get_by_text("Disabled", exact=True)).to_be_visible()
            user_row.get_by_role("button", name="Enable jordan.lee").click()
            pw_expect(user_row.get_by_text("Active", exact=True)).to_be_visible()
            self_row = page.locator("#users-rows tr", has_text="alex.smith")
            pw_expect(self_row.get_by_role("button", name="Disable alex.smith")).to_be_disabled()
            _assert_axe_clean(page, "desktop light Settings after user flows")
            page.emulate_media(color_scheme="dark")
            _assert_axe_clean(page, "desktop dark Settings after user flows")
            page.emulate_media(color_scheme="light")

            # 5. Global Stop modal opens cleanly, Escape dismisses it, and activation updates UI.
            page.get_by_role("tab", name="Fleet").click()
            page.get_by_role("button", name="Global Stop").click()
            stop_dialog = page.locator("#stop-dialog")
            stop_dialog.wait_for(state="visible", timeout=5000)
            page.keyboard.press("Escape")
            stop_dialog.wait_for(state="hidden", timeout=5000)

            page.get_by_role("button", name="Global Stop").click()
            stop_dialog.get_by_label("Why are you pausing changes?").fill("Browser gate check")
            stop_dialog.get_by_role("button", name="Pause all radio changes").click()
            stop_dialog.wait_for(state="hidden", timeout=10000)
            page.get_by_text("Browser gate check").first.wait_for(timeout=10000)

            # Resume round-trip against the real Rust server: the banner and
            # topbar offer Resume while stopped, and resuming clears Stop.
            pw_expect(page.locator("#stop-resume")).to_be_visible()
            page.locator("#stop-resume").click()
            resume_dialog = page.locator("#resume-dialog")
            pw_expect(resume_dialog).to_be_visible()
            resume_dialog.get_by_label("Why are you resuming changes?").fill("Browser gate resumed")
            resume_dialog.get_by_role("button", name="Resume operations").click()
            pw_expect(resume_dialog).to_be_hidden()
            pw_expect(page.get_by_role("button", name="Global Stop")).to_be_visible()
            pw_expect(page.locator("#stop-resume")).to_be_hidden()

            # 6. Mobile viewport (390x844): zero horizontal overflow + WCAG 2.2 AA clean.
            page.set_viewport_size({"width": 390, "height": 844})
            page.wait_for_timeout(150)
            overflow = page.evaluate(
                "() => document.documentElement.scrollWidth - window.innerWidth"
            )
            assert overflow <= 0, f"Mobile horizontal overflow detected: {overflow}px"
            _assert_axe_clean(page, "mobile 390x844 Fleet")
            page.get_by_role("tab", name="Settings").click()
            pw_expect(page.locator("#settings-form")).to_be_visible()
            page.wait_for_timeout(150)
            mobile_overflow = page.evaluate(
                "() => document.documentElement.scrollWidth - window.innerWidth"
            )
            assert mobile_overflow <= 0, f"Mobile Settings overflow detected: {mobile_overflow}px"
            _assert_axe_clean(page, "mobile 390x844 Settings")
            if screenshot_dir:
                page.screenshot(path=str(Path(screenshot_dir) / "mobile-settings.png"), full_page=True)

            assert http_errors == [], f"HTTP >=400 responses during UI flows: {http_errors}"
            assert console_errors == [], f"Browser console errors: {console_errors}; http_errors={http_errors}"
            assert page_errors == [], f"Uncaught page errors: {page_errors}"
        finally:
            browser.close()


@pytest.mark.known_bug(
    reason="The Overview tab is part of the Rust console.",
    issue="https://github.com/sixtyops/manager/issues/1496",
)
def test_overview_schedule_and_pace(manager, admin_client):
    from playwright.sync_api import expect

    def settings():
        return admin_client.get("/api/settings").json()["settings"]

    with sync_playwright() as playwright:
        browser = _launch_browser(playwright)
        try:
            context = browser.new_context(bypass_csp=True, has_touch=True)
            context.add_cookies([{
                "name": "session_id",
                "value": admin_client.cookies["session_id"],
                "url": manager.url,
            }])
            page = context.new_page()
            page.set_default_timeout(7000)
            errors = []
            page.on("pageerror", lambda error: errors.append(str(error)))
            page.on("response", lambda res: errors.append(res.url) if res.status >= 400 else None)
            page.goto(manager.url, wait_until="networkidle")
            tab = page.get_by_role("tab", name="Overview")
            tab.click()
            panel = page.get_by_role("tabpanel", name="Overview")
            expect(panel.get_by_text("Schedule off")).to_be_visible()
            scale = panel.locator(".wave-scale")
            expect(scale).to_be_hidden()
            expect(panel.get_by_text("No recorded activity in this period.")).to_be_visible()
            panel.get_by_role("button", name="Open settings").click()
            expect(page.get_by_role("tabpanel", name="Settings")).to_be_visible()
            response = admin_client.put("/api/settings", json={
                "schedule_enabled": True,
                "schedule_days": "mon,tue,wed,thu,fri,sat,sun",
                "schedule_start_hour": 2,
                "schedule_end_hour": 5,
                "timezone": "America/Chicago",
                "firmware_window_ramp_minutes": [30, 90, 120],
            })
            assert response.is_success
            tab.click()
            pace = panel.get_by_role("slider", name="Pace · first window")
            expect(pace).to_have_value("30")
            expect(scale).to_be_visible()
            pace.press("End")
            expect(pace).to_have_value("90")
            panel.get_by_role("button", name="Save pace").click()
            page.get_by_role("dialog").get_by_role("button", name="Cancel").click()
            assert settings()["firmware_window_ramp_minutes"] == "[30,90,120]"
            pace.press("ArrowLeft")
            panel.get_by_role("button", name="Save pace").click()
            page.get_by_role("dialog").get_by_role("button", name="Save limit").click()
            expect(panel.get_by_role("button", name="Save pace")).to_be_hidden()
            expect(pace).to_be_visible()
            expect(pace).to_have_value("89")
            assert settings()["firmware_window_ramp_minutes"] == "[89,90,120]"
            assert admin_client.get("/api/firmware/rollouts").json()["rollouts"] == []
            # Use fixed dates to check the estimate, prior year, and held devices across every size.
            start = 1797321600000
            history = [
                [start // 1000 - 7200 - offset * 86400, 8 + (offset * 13) % 19, 3, 0]
                for offset in range(30)
            ]
            data = {
                "now_ms": start - 3600000,
                "ramp_minutes": [30, 120],
                "seconds_per_update": 300,
                "windows": [[start + i * 86400000, start + i * 86400000 + 9900000] for i in range(30)],
                "hourly": history + [[hour - 365 * 86400, count // 2, 0, 0] for hour, count, _, _ in history],
            }
            plan = {
                "window": {
                    "enabled": True, "start_utc_ms": start, "timezone": "America/Chicago",
                    "window_end_utc_ms": start + 10800000, "cutoff_utc_ms": start + 1800000,
                },
                "groups": [{"device_count": 96}, {"device_count": 9, "blocked_reason": "Hold"}],
            }
            page.route("**/api/firmware/overview", lambda route: route.fulfill(json=data))
            page.route("**/api/firmware/plan-preview", lambda route: route.fulfill(json=plan))
            tab.click()
            expect(panel.get_by_role("button", name="9 blocked Review plan")).to_be_visible()
            expect(pace).to_have_value("30")
            expect(panel.get_by_role("button", name="Next wave")).to_be_visible()
            hours = scale.locator("#wave-ticks text")
            expect(hours).to_have_text(["01", "02", "03", "04", "05", "06"])
            marker = scale.locator("#wave-cutoff")
            assert float(marker.get_attribute("x1").rstrip("%")) == pytest.approx(100 / 6)
            details = panel.get_by_text("Estimate details", exact=True)
            expect(details).to_be_hidden()
            panel.get_by_role("button", name="Est. finish").tap()
            expect(details).to_be_visible()
            page.keyboard.press("Escape")
            expect(details).to_be_hidden()
            first_finish = panel.locator("#overview-finish").inner_text()
            pace.press("End")
            expect(panel.locator("#overview-finish")).not_to_have_text(first_finish)
            nights = panel.locator("#overview-nights")
            expect(nights).to_contain_text("24 updates/night")
            expect(nights).to_contain_text("Dec 15 · Dec 16 · Dec 17")
            expect(panel.locator("#overview-cutoff")).to_have_text("Draft cutoff 04:00")
            assert float(marker.get_attribute("x1").rstrip("%")) == pytest.approx(200 / 3)
            expect(panel.locator("#overview-finish")).to_have_text("Dec 18")
            pace.press("Home")
            panel.get_by_label("Last year").check()
            expect(panel.get_by_text(f"{sum(n // 2 for _, n, _, _ in history)} last year")).to_be_visible()
            panel.get_by_role("slider", name="Inspect activity by day").press("Home")
            expect(panel.locator("#overview-total")).to_contain_text("UTC")
            panel.get_by_role("button", name="Config fixes").click()
            expect(panel.locator("#overview-total")).to_have_text("90")
            panel.get_by_role("button", name="Updates", exact=True).click()
            for width, height in [(1440, 900), (1280, 800), (890, 626), (669, 867), (466, 678), (382, 580), (320, 568)]:
                page.set_viewport_size({"width": width, "height": height})
                assert page.evaluate("document.documentElement.scrollWidth <= innerWidth")
                expect(page.get_by_role("button", name="Global Stop", exact=True)).to_be_visible()
                _assert_axe_clean(page, f"Overview {width}")
                if output := os.environ.get("MANAGER_UI_SCREENSHOT_DIR"):
                    Path(output).mkdir(parents=True, exist_ok=True)
                    page.screenshot(path=str(Path(output) / f"overview-{width}.png"), full_page=True)
            plan["groups"][0]["device_count"] = 14
            tab.click()
            expect(nights.locator("strong")).to_have_text(["6", "6", "2"])
            late = start - 3 * 3600000
            data.update(now_ms=late - 3600000, windows=[[late, late + 45 * 60000]])
            plan["window"].update(
                start_utc_ms=late, window_end_utc_ms=late + 3600000, cutoff_utc_ms=late + 30 * 60000,
            )
            tab.click()
            expect(hours).to_have_text(["22", "23", "00", "01"])
            pace.press("End")
            expect(marker).to_have_attribute("x1", "75%")
            expect(panel.locator("#overview-cutoff")).to_have_text("Draft cutoff 23:45")
            page.unroute("**/api/firmware/plan-preview")
            page.unroute("**/api/firmware/overview")
            panel.get_by_role("button", name="Review plan").tap()
            expect(page.get_by_role("tabpanel", name="Firmware & Rollouts")).to_be_visible()
            assert not errors
        finally:
            browser.close()


@pytest.mark.known_bug(
    reason="Python v1 does not serve the SvelteKit console.",
    issue="https://github.com/sixtyops/manager/issues/1499",
)
@pytest.mark.parametrize("width,height", [(1440, 900), (1280, 800), (890, 626), (466, 678)])
def test_next_console(manager, admin_client, width, height):
    from playwright.sync_api import expect

    from acceptance.test_inventory import verify_inventory_recovery

    with manager.client() as guest:
        assert guest.get("/next", follow_redirects=False).headers["location"] == "/login"
    verify_inventory_recovery(admin_client)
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
    shell = admin_client.get("/next")
    assert shell.status_code == 200
    assert shell.headers["content-security-policy"] == admin_client.get("/").headers["content-security-policy"]
    assert '<script src="/next/start.js">' in shell.text
    assert admin_client.get("/next/missing.js").status_code == 404
    with sync_playwright() as playwright:
        browser = _launch_browser(playwright)
        try:
            context = browser.new_context(viewport={"width": width, "height": height})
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
            page.goto(f"{manager.url}/#overview", wait_until="networkidle")
            page.get_by_role("link", name="Open new console").click()
            expect(page).to_have_url(f"{manager.url}/next/")
            page.wait_for_load_state("networkidle")
            assert not errors, errors
            main = page.get_by_role("main")
            nav = page.get_by_role("navigation", name="Main")

            def click(name, root=main):
                root.get_by_role("button", name=name, exact=True).click()

            def check(label):
                title = {"Firmware": "Versions", "Backups": "Configuration backups", "Enabled schedule": "Overview"}.get(label, label)
                expect(main.get_by_role("heading", level=1)).to_have_text(title)
                expect(main.get_by_role("status")).to_have_count(0)
                expect(main.get_by_role("alert")).to_have_count(0)
                assert page.evaluate("document.documentElement.scrollWidth <= innerWidth"), label
                assert not page.evaluate("window.policyErrors"), label
                assert not errors, errors
                _assert_axe_clean(page, label)
                if output := os.environ.get("MANAGER_UI_SCREENSHOT_DIR"):
                    Path(output).mkdir(parents=True, exist_ok=True)
                    name = label.lower().replace(" ", "-")
                    page.screenshot(path=str(Path(output) / f"next-{width}-{name}.png"), full_page=True)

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
            for name, label in (("offline", "Fleet alerts"), ("Config drift", "Config drift"), ("Review plan", "Plan review")):
                main.get_by_role("button", name=name).click()
                check(label)
                click("Overview", nav)
            for label in ("Fleet", "Config", "Firmware"):
                click(label, nav)
                check(label)
                if label == "Fleet":
                    main.get_by_role("button", name="North ridge").click()
                    main.locator("summary").filter(has_text="192.0.2.31").click()
                    main.locator("summary").filter(has_text="192.0.2.32").click()
                    expect(main.get_by_role("link", name="192.0.2.32")).to_have_attribute("href", "https://192.0.2.32/")
                    check(label)
                if label == "Config":
                    main.get_by_role("button", name="Unknown", exact=True).click()
                    main.get_by_role("button", name="ntp 192.0.2.31").click()
                    expect(main.get_by_text("Effective · all")).to_be_visible()
                    check(label)
            for label in ("Safeguards", "Progress", "Timing"):
                click(label)
                check(label)
            main.get_by_role("combobox", name="Start", exact=True).select_option("2")
            main.get_by_role("combobox", name="End", exact=True).select_option("5")
            main.get_by_label("Time zone").fill("America/Chicago")
            click("Tue")
            main.get_by_label("Maintenance window").check()
            click("Review changes")
            click("Save changes", page.get_by_role("dialog"))
            expect(page.get_by_role("dialog")).not_to_be_visible()
            saved = admin_client.get("/api/settings").json()["settings"]
            assert saved["schedule_days"] == "tue"
            assert saved["schedule_start_hour"] == "2"
            click("Overview", nav)
            pace = main.get_by_role("slider", name="Pace", exact=False)
            expect(pace).to_have_value("30")
            pace.press("ArrowRight")
            click("Save pace")
            click("Save limit", page.get_by_role("dialog"))
            expect(page.get_by_role("dialog")).not_to_be_visible()
            assert admin_client.get("/api/settings").json()["settings"]["firmware_window_ramp_minutes"] == "[31,120]"
            check("Enabled schedule")
            click("More", nav)
            check("More")
            for label in ("Activity history", "Backups", "Arming keys", "System settings"):
                main.get_by_role("button", name=label).click()
                check(label)
                click("More", nav)
            click("Firmware", nav)
            main.get_by_role("link", name="Upload, approve", exact=False).click()
            expect(page.get_by_role("tabpanel", name="Firmware & Rollouts")).to_be_visible()
            assert not errors, errors
        finally:
            browser.close()


@pytest.mark.known_bug(
    reason="Python v1 does not serve the SvelteKit console.",
    issue="https://github.com/sixtyops/manager/issues/1499",
)
@pytest.mark.parametrize("role", ["viewer", "operator"])
def test_next_console_non_admin(manager, admin_client, admin_password, role):
    from playwright.sync_api import expect

    from acceptance.auth import login

    assert admin_client.post("/api/users", json={
        "username": role, "password": admin_password, "role": role,
    }).status_code == 200
    with manager.client() as client, sync_playwright() as playwright:
        login(client, role, admin_password)
        browser = _launch_browser(playwright)
        try:
            context = browser.new_context()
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
            nav = page.get_by_role("navigation", name="Main")
            nav.get_by_role("button", name="Firmware").click()
            expect(page.get_by_text("An administrator can review", exact=False)).to_be_visible()
            page.get_by_role("button", name="Timing").click()
            expect(page.get_by_label("Maintenance window")).to_be_disabled()
            expect(page.get_by_role("button", name="Review changes")).to_have_count(0)
            nav.get_by_role("button", name="More").click()
            expect(page.get_by_role("button", name="System settings")).to_be_visible()
            expect(page.get_by_role("button", name="Arming keys")).to_have_count(0)
            page.get_by_role("button", name="Sign out").click()
            expect(page).to_have_url(f"{manager.url}/login")
            assert not errors, errors
        finally:
            browser.close()
