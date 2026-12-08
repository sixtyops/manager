"""Updates drawer firmware list (#1013): one 44 px row per version, one status word."""
import re
from pathlib import Path

TEMPLATE = Path(__file__).resolve().parents[1] / 'updater/templates/monitor.html'


def _source():
    return TEMPLATE.read_text(encoding='utf-8')


def _function(source, name):
    body = source.split(f'function {name}(', 1)[1]
    return body.split('\n        }\n', 1)[0]


def test_status_uses_one_word_and_plain_tap_texts():
    status = _function(_source(), 'drawerFwStatus')
    for word in ("'Incomplete'", "'Blocked'", "'Waiting'", "'Duplicate'", "'Beta'", "'Ready'"):
        assert word in status
    for text in ('New version. Installs after ${hold.clears_at.slice(0, 10)}.',
                 'Installs in scheduled updates (waited ${days} days).',
                 'Installs in scheduled updates (a working device already runs it).',
                 'Manager could not check the firmware hold, so scheduled updates for this model are paused. '
                 'You cannot fix this here. Ask the Manager owner to check the Manager log.',
                 'Stored only. Scheduled updates use the pinned version (or Latest). Tap this row to pin it.',
                 'Tachyon test build. Not installed unless beta firmware is on.'):
        assert text in status
    # The first word that applies wins; the detail keeps every sentence.
    assert "return { word: words[0] || null, detail: detail.join(' ') };" in status


def test_stored_only_file_shows_no_blocked_word():
    status = _function(_source(), 'drawerFwStatus')
    stored = status.split("hold.reason === 'family_unselected') {", 1)[1].split('} else', 1)[0]
    assert 'Stored only.' in stored and 'words.push' not in stored
    assert "words.push('Blocked');" in status.split("hold.reason === 'family_unselected')", 1)[1]


def test_drawer_has_no_old_labels_or_chips():
    source = _source()
    render = _function(source, 'renderDrawerFirmware')
    for old in ('Held', 'Cleared', 'Hold unavailable', 'Firmware Hold unavailable',
                'drawer-fw-chip', 'drawer-fw-quarantine-label', 'drawer-fw-beta-label'):
        assert old not in render
        assert old not in _function(source, 'drawerFwStatus')
    assert 'drawer-fw-chip' not in source
    assert 'dashed' not in re.search(r'\.drawer-fw-item \{[^}]*\}', source).group(0)


def test_row_markup_pins_removes_and_opens_detail():
    source = _source()
    render = _function(source, 'renderDrawerFirmware')
    assert 'class="drawer-fw-item${isActive ? \' active\' : \'\'}"' in render
    assert 'onclick="selectDrawerFw(\'${escapedName}\',\'${type}\')"' in render
    assert 'onclick="deleteDrawerFw(\'${escapedName}\',\'${type}\',event)"' in render
    assert 'onclick="toggleDrawerFwDetail(this,event)"' in render
    assert 'title="${st.detail}"' in render
    assert '<div class="drawer-fw-detail" role="status" hidden>' in render
    # A row with no word keeps its detail as the row title.
    assert '${st.word ? \'\' : ` title="${st.detail}"`}' in render
    assert 'drawer-fw-warn' not in render and 'drawer-fw-dup' not in render
    # Latest is first and has no remove mark.
    latest = render.split("if (type !== 'unknown') {", 1)[1].split('for (const f of groups[type])', 1)[0]
    assert 'Latest' in latest and 'drawer-fw-del' not in latest
    toggle = _function(source, 'toggleDrawerFwDetail')
    assert 'ev.stopPropagation();' in toggle


def test_rows_and_targets_are_44px():
    source = _source()
    item = re.search(r'\n        \.drawer-fw-item \{[^}]*\}', source).group(0)
    assert 'height: 44px;' in item
    assert 'grid-template-columns: 16px minmax(0, 1fr) auto 44px;' in item
    status = re.search(r'\n        \.drawer-fw-status \{[^}]*\}', source).group(0)
    assert 'min-width: 44px;' in status and 'height: 44px;' in status
    assert 'text-decoration: underline dotted;' in status
    delete = re.search(r'\n        \.drawer-fw-del \{[^}]*\}', source).group(0)
    assert 'width: 44px;' in delete and 'height: 44px;' in delete
    assert '.drawer-fw-item.active { background: #E6F4F1; }' in source
    assert '.drawer-fw-status.waiting > span {' in source
    assert '.drawer-fw-status.blocked > span {' in source and 'var(--danger-bg)' in source


def test_narrow_phone_shrinks_text_after_phone_block():
    source = _source()
    narrow = source.index('@media (max-width: 360px) {')
    assert narrow > source.rindex('@media (max-width: 768px) {')
    block = source[narrow:].split('\n        }\n', 1)[0]
    assert '.drawer-fw-item { font-size: 0.875rem; }' in block
    assert '.drawer-fw-status { font-size: 0.75rem; padding: 0 8px; }' in block
