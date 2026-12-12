"""Updates drawer firmware list (#1013): one 44 px row per version, one status word."""
import json
import re
import shutil
import subprocess
from pathlib import Path

import pytest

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
    # The pin, status and remove controls are sibling buttons, not nested.
    assert '<div class="drawer-fw-item${isActive ? \' active\' : \'\'}">`' in render
    assert ('<button type="button" class="drawer-fw-pick" aria-pressed="${isActive}" '
            'onclick="selectDrawerFw(\'${escapedName}\',\'${type}\')"') in render
    assert 'role="button"' not in render and 'tabindex' not in render
    assert 'onclick="deleteDrawerFw(\'${escapedName}\',\'${type}\',event)"' in render
    assert 'onclick="toggleDrawerFwDetail(this,event)"' in render
    assert 'title="${st.detail}"' in render
    assert '<div class="drawer-fw-detail" role="status" hidden>' in render
    # A row with no word keeps its detail as the row title.
    assert '${st.word ? \'\' : ` title="${st.detail}"`}><span class="drawer-fw-ver">' in render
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
    assert 'grid-template-columns: minmax(0, 1fr) auto 44px;' in item
    pick = re.search(r'\n        \.drawer-fw-pick \{[^}]*\}', source).group(0)
    assert 'height: 44px;' in pick and 'grid-template-columns: 16px minmax(0, 1fr);' in pick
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


NODE = shutil.which('node')
BETA = 'Tachyon test build. Not installed unless beta firmware is on.'


@pytest.mark.skipif(NODE is None, reason='node is not installed')
@pytest.mark.parametrize('hold, word, first_sentence', [
    ({'held': False, 'available': True, 'clears_at': '2026-11-28T00:00:00', 'cleared_by_device': False},
     'Beta', 'Installs in scheduled updates (waited 6 days).'),
    ({'held': True, 'available': True, 'clears_at': '2026-12-14T00:00:00'},
     'Waiting', 'New version. Installs after 2026-12-14.'),
    ({'held': True, 'available': False, 'reason': 'scheduler_unavailable'},
     'Blocked', 'Manager could not check the firmware hold'),
    ({'held': True, 'available': False, 'reason': 'family_unselected'},
     'Beta', 'Stored only.'),
], ids=['ready', 'waiting', 'blocked', 'stored'])
def test_beta_file_word_and_both_sentences(hold, word, first_sentence):
    script = (
        'const document = { getElementById: () => null };\n'
        + 'function drawerFwStatus(' + _function(_source(), 'drawerFwStatus') + '\n        }\n'
        + 'console.log(JSON.stringify(drawerFwStatus('
        + json.dumps({'channel': 'beta', 'effective_hold': hold}) + ')));'
    )
    result = subprocess.run([NODE, '-e', script], capture_output=True, text=True, timeout=30)
    assert result.returncode == 0, result.stderr
    status = json.loads(result.stdout)
    assert status['word'] == word
    assert first_sentence in status['detail'] and BETA in status['detail']


def test_latest_row_shows_resolved_version_muted_in_status_column():
    source = _source()
    render = _function(source, 'renderDrawerFirmware')
    latest = render.split("if (type !== 'unknown') {", 1)[1].split('for (const f of groups[type])', 1)[0]
    # Every stored file of the model feeds the resolver, so a hidden beta target resolves.
    assert 'fwLatestResolution(type, allGroups[type] || [])' in latest
    assert 'allGroups = groupByType(drawerFwFiles)' in render
    assert 'if (resolved) html += `<span class="drawer-fw-resolved"' in latest
    assert 'else if (latest.pending) html += `<span class="drawer-fw-resolved"' in latest
    assert '>After save</span>' in latest
    # The version sits in the status column, muted, and is not a control.
    css = re.search(r'\n        \.drawer-fw-resolved \{[^}]*\}', source).group(0)
    assert 'grid-column: 2;' in css and 'color: var(--text-muted);' in css
    assert '.drawer-fw-item.active .drawer-fw-resolved { color: var(--text-subtle); }' in source
    assert 'drawer-fw-del' not in latest


def test_saved_firmware_state_is_kept_apart_from_the_draft():
    source = _source()
    load = _function(source, 'loadDrawerFirmware')
    saved = load.split('drawerFwSaved = {', 1)[1].split('};\n                const betaToggle', 1)[0]
    assert 'beta: drawerBetaEnabled' in saved
    for key in ('selected_firmware_30x', 'selected_firmware_303l', 'selected_firmware_tns100'):
        assert f"fwPinned('{key}')" in saved
    # A pick or a beta toggle changes the draft only.
    assert 'drawerFwSaved' not in _function(source, 'selectDrawerFw')
    assert 'drawerFwSaved' not in _function(source, 'toggleDrawerBeta')


def _file(name, channel='stable', deployable=True):
    return {'name': name, 'channel': channel, 'deployable': deployable}


STABLE_2 = _file('a-2.0.0')
STABLE_1 = _file('a-1.0.0')
BETA_3 = _file('a-3.0.0', 'beta')
UNVERIFIED_STABLE_4 = _file('a-4.0.0', deployable=False)
UNVERIFIED_BETA_5 = _file('a-5.0.0', 'beta', deployable=False)


def _newest_first(*files):
    return sorted(files, key=lambda f: [int(n) for n in re.findall(r'\d+', f['name'])], reverse=True)


@pytest.mark.skipif(NODE is None, reason='node is not installed')
@pytest.mark.parametrize('saved_pinned, saved_beta, draft_beta, draft_pick, target, files, expected', [
    # Latest is saved: the stored target is exact.
    (False, False, False, '', 'a-2.0.0', [STABLE_2, STABLE_1], {'name': 'a-2.0.0'}),
    # Latest is saved and the stored target is not verified: claim nothing, even
    # though an older verified file exists.
    (False, False, False, '', 'a-4.0.0', [UNVERIFIED_STABLE_4, STABLE_2], {}),
    # Latest is saved and the stored target is a beta file the list hides (beta off).
    (False, False, False, '', 'a-3.0.0', [BETA_3, STABLE_2], {'name': 'a-3.0.0'}),
    # Latest is saved, the draft pins another file: the saved resolution stays.
    (False, False, False, 'a-1.0.0', 'a-2.0.0', [STABLE_2, STABLE_1], {'name': 'a-2.0.0'}),
    # Latest is saved and nothing is stored.
    (False, False, False, '', '', [STABLE_2], {}),
    # A pin is saved and kept: derive the newest verified stable file.
    (True, False, False, 'a-1.0.0', 'a-1.0.0', [STABLE_2, STABLE_1], {'name': 'a-2.0.0'}),
    # An unverified newest stable file never shows as Latest.
    (True, False, False, 'a-1.0.0', 'a-1.0.0', [UNVERIFIED_STABLE_4, STABLE_2, STABLE_1], {'name': 'a-2.0.0'}),
    # An unverified newest beta file never shows as Latest, with beta saved on.
    (True, True, True, 'a-1.0.0', 'a-1.0.0', [UNVERIFIED_BETA_5, STABLE_2, STABLE_1], {'name': 'a-2.0.0'}),
    # A verified beta file wins when beta is saved on.
    (True, True, True, 'a-1.0.0', 'a-1.0.0', [BETA_3, STABLE_2, STABLE_1], {'name': 'a-3.0.0'}),
    # A saved pin on a hidden beta file stays: Latest shows that file.
    (True, False, False, 'a-3.0.0', 'a-3.0.0', [BETA_3, STABLE_2], {'name': 'a-3.0.0'}),
    # A saved pin on a hidden beta file with no stable file stays too.
    (True, False, False, 'a-3.0.0', 'a-3.0.0', [BETA_3], {'name': 'a-3.0.0'}),
    # A saved pin newer than the newest stable file stays: Latest shows the pin.
    (True, False, False, 'a-4.0.0', 'a-4.0.0', [_file('a-4.0.0'), STABLE_2], {'name': 'a-4.0.0'}),
    # A newer pin that is not verified does not stay: derive the newest verified file.
    (True, False, False, 'a-4.0.0', 'a-4.0.0', [UNVERIFIED_STABLE_4, STABLE_2], {'name': 'a-2.0.0'}),
    # The pinned file is not verified: the newest verified file is the answer.
    (True, False, False, 'a-1.0.0', 'a-1.0.0', [STABLE_2, _file('a-1.0.0', deployable=False)], {'name': 'a-2.0.0'}),
    # Nothing is verified.
    (True, False, False, 'a-1.0.0', 'a-1.0.0', [UNVERIFIED_STABLE_4], {}),
    # A draft click on Latest for a saved pin: the pin is not the resolution.
    (True, False, False, '', 'a-1.0.0', [STABLE_2, STABLE_1], {'pending': True}),
    # A draft beta change: the saved resolution is stale, with a pin saved or not.
    (True, False, True, 'a-1.0.0', 'a-1.0.0', [BETA_3, STABLE_2, STABLE_1], {'pending': True}),
    (False, False, True, '', 'a-2.0.0', [BETA_3, STABLE_2], {'pending': True}),
    (False, True, False, '', 'a-3.0.0', [BETA_3, STABLE_2], {'pending': True}),
], ids=['latest-exact', 'latest-unverified-target', 'latest-hidden-beta', 'latest-draft-pin',
        'latest-no-target', 'pinned-derives', 'pinned-skips-unverified-stable',
        'pinned-skips-unverified-beta', 'pinned-beta-follows', 'pinned-hidden-beta-held',
        'pinned-hidden-beta-only', 'pinned-newer-held', 'pinned-newer-unverified',
        'pinned-target-unverified', 'pinned-nothing-verified', 'draft-latest-on-pin',
        'draft-beta-on-pin', 'draft-beta-on-latest', 'draft-beta-off-latest'])
def test_fw_latest_resolution(saved_pinned, saved_beta, draft_beta, draft_pick, target, files, expected):
    source = _source()
    helpers = ''.join(
        'function ' + n + '(' + _function(source, n) + '\n        }\n'
        for n in ('fwExtractVersion', 'fwExtractRev', 'fwCompareVersions', 'fwLatestResolution'))
    script = (
        f'const drawerFwActive = {{ t: {json.dumps(target)} }};\n'
        f'const drawerFwSelected = {{ t: {json.dumps(draft_pick)} }};\n'
        f'const drawerBetaEnabled = {json.dumps(draft_beta)};\n'
        f'const drawerFwSaved = {{ beta: {json.dumps(saved_beta)}, pinned: {{ t: {json.dumps(saved_pinned)} }} }};\n'
        + helpers
        + f'console.log(JSON.stringify(fwLatestResolution("t", {json.dumps(_newest_first(*files))})));'
    )
    result = subprocess.run([NODE, '-e', script], capture_output=True, text=True, timeout=30)
    assert result.returncode == 0, result.stderr
    assert json.loads(result.stdout) == expected
