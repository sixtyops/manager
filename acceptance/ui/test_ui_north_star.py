"""Browser checks for North Star operator setup and form layout."""

from __future__ import annotations

import os
from pathlib import Path

import pytest

playwright_sync = pytest.importorskip("playwright.sync_api")
sync_playwright = playwright_sync.sync_playwright


def _launch_browser(p):
    executable = os.environ.get("PLAYWRIGHT_CHROMIUM_EXECUTABLE")
    if executable and Path(executable).is_file():
        return p.chromium.launch(headless=True, executable_path=executable)
    return p.chromium.launch(headless=True)


@pytest.mark.known_bug(
    reason="Python v1 does not serve the Rust v2 operator console.",
    issue="https://github.com/sixtyops/manager/issues/1303",
)
def test_visible_checkboxes_align_with_inline_labels(manager, admin_password):
    with sync_playwright() as p:
        browser = _launch_browser(p)
        try:
            page = browser.new_page(viewport={"width": 1280, "height": 800})
            page.goto(f"{manager.url}/setup", wait_until="networkidle")
            page.get_by_label("Your username").fill("admin")
            page.get_by_label("New password").fill(admin_password)
            page.get_by_label("Confirm password").fill(admin_password)
            with page.expect_navigation(timeout=15000):
                page.get_by_role("button", name="Set password").click()
            page.get_by_label("Username").fill("admin")
            page.get_by_label("Password").fill(admin_password)
            with page.expect_navigation(timeout=15000):
                page.get_by_role("button", name="Sign in").click()
            page.get_by_role("navigation", name="Main").get_by_role("button", name="More").click()
            page.get_by_role("button", name="System settings").click()
            page.get_by_text("Saved preferences", exact=True).click()
            page.get_by_role("checkbox", name="Weather checks").wait_for()

            alignment = page.locator('input[type="checkbox"]:visible').evaluate_all(
                """inputs => inputs.map(input => {
                    const label = input.labels && input.labels[0];
                    const box = input.getBoundingClientRect();
                    if (!label) return {name: input.name || input.id || '(unnamed)', missingLabel: true};
                    const walker = document.createTreeWalker(label, NodeFilter.SHOW_TEXT);
                    const rects = [];
                    while (walker.nextNode()) {
                        const range = document.createRange();
                        range.selectNodeContents(walker.currentNode);
                        rects.push(...Array.from(range.getClientRects()));
                    }
                    const textRects = rects.filter(rect => rect.width > 0 && rect.height > 0);
                    const overlaps = textRects.some(rect => Math.min(box.bottom, rect.bottom) > Math.max(box.top, rect.top));
                    return {name: input.name || input.id || '(unnamed)', overlaps, text: label.innerText.trim()};
                })"""
            )
            assert alignment, "The rendered Manager UI has no visible checkbox controls"
            failures = [item for item in alignment if item.get("missingLabel") or not item.get("overlaps")]
            assert not failures, f"Checkboxes must overlap their inline label text vertically: {failures}"
        finally:
            browser.close()
