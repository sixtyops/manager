from pathlib import Path


TEMPLATE = Path(__file__).resolve().parents[1] / "updater/templates/monitor.html"


def test_manual_update_guidance_uses_the_target_family_selection():
    source = TEMPLATE.read_text()
    handler = source.split("async function triggerUpdate(type, id, mode)", 1)[1].split(
        "// Mark as updating for visual feedback", 1
    )[0]

    assert "Updates > Firmware" in handler
    assert "selected_firmware_30x" in handler
    assert "selected_firmware_303l" in handler
    assert "selected_firmware_tns100" in handler
    assert "ips.map(ip => fleetStatusMap.get(ip)?.target_version)" in handler
    assert "Go to Settings and select a firmware file" not in handler
