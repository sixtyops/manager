"""The phone layout gives controls 44 pt hit areas and 16 px text; desktop keeps its density."""
import re
from pathlib import Path

ROOT = Path(__file__).resolve().parents[1]
TEMPLATE = ROOT / 'updater/templates/monitor.html'
COMMON = ROOT / 'static/common.css'


def _mobile_block(source):
    blocks = re.findall(r'@media \(max-width: 768px\) \{(.*?)\n(?:        |)\}\n', source, flags=re.S)
    assert blocks, 'no 768px media block'
    return blocks[-1]


def test_desktop_type_scale_unchanged():
    source = TEMPLATE.read_text()
    root = source.split(':root {', 1)[1].split('}', 1)[0]
    assert '--text-base: 0.8125rem;' in root


def test_phone_block_raises_text_and_targets():
    block = _mobile_block(TEMPLATE.read_text())
    assert ':root { --text-base: 1rem; }' in block
    assert re.search(r'\.toggle::before, \.toggle-sm::before, \.expand-toggle::before', block)
    assert 'height: 44px; transform: translate(-50%, -50%);' in block
    assert re.search(r'\.tree-table input\[type="checkbox"\],\s*\.config-section-body input\[type="checkbox"\] \{[^}]*width: 44px; height: 44px;', block)
    for selector in ('.btn', '.cfg-save-btn', '.fleet-chip', '.user-btn', '.sh-segmented .sh-view-tab',
                     '.drawer-fw-item', '.drawer-fw-status', '.drawer-fw-meta a', '.dropdown-item'):
        assert selector in block
    # These selectors outrank the phone .btn and .drawer-day-btn rules.
    assert '.drawer-day-btn, .drawer-day-btn.active { padding: 3px 0; font-size: 1rem; }' in block
    assert '.status-bar-actions .btn, .status-bar-inline-actions .btn { font-size: 1rem; }' in block


def test_login_fields_are_16px_on_phones():
    block = _mobile_block(COMMON.read_text())
    assert '.form-group input' in block and 'font-size: 1rem' in block and 'min-height: 44px' in block
    assert re.search(r'a\.back-link \{[^}]*min-height: 44px;[^}]*font-size: 1rem;', block)
