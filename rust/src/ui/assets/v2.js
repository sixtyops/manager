'use strict';

const $ = (selector) => document.querySelector(selector);
const $$ = (selector) => Array.from(document.querySelectorAll(selector));

const state = {
  sites: [],
  topologySites: [],
  devices: [],
  meRole: null,
  meUsername: null,
  isViewer: true,
  fleetStatus: 'all',
  collapsedSites: new Set(),
  collapsedAps: new Set(),
  editingDeviceId: null,
  configView: null,
  ws: null,
  wsRetryMs: 1000,
  wsReconnectTimer: null,
  wsRefreshTimer: null,
  wsDisabled: false,
  wsAuthFailed: false,
  wsGotInitialSnapshot: false,
  wsConnectedAt: null,
  recoveryVerified: false,
  activeKeyCount: 0,
  usableKeyCount: 0,
  requireHardwareKey: true,
  armingPolicyLoaded: false,
  savingArmingPolicy: false,
  activeTab: 'fleet',
  confirmCallback: null,
  planPreview: null,
  fleetRefreshTimer: null,
  fleetRefreshTicks: 0,
  pendingProbe: null,
  stopStopped: null,
  settingsLoaded: null,
};

function updateOnboarding() {
  const strip = $('#onboarding-strip');
  if (!strip) return;
  const hasDevices = state.devices.length > 0;
  const hasKeys = state.usableKeyCount > 0;
  const allDone = state.recoveryVerified && hasKeys && hasDevices;
  strip.hidden = allDone;
  if (allDone) return;

  $('#step-recovery').dataset.done = String(state.recoveryVerified);
  $('#step-recovery-hint').textContent = state.recoveryVerified
    ? 'Backup password verified'
    : 'Unlocks encrypted radio logins';
  $('#step-recovery-go').hidden = state.recoveryVerified || state.isViewer;

  $('#step-yubikey').dataset.done = String(hasKeys);
  $('#step-yubikey-hint').textContent = hasKeys
    ? `${state.usableKeyCount} ready`
    : 'Required to approve radio writes';
  $('#step-yubikey-go').textContent = hasKeys ? 'View' : 'Register';
  $('#step-yubikey-go').hidden = state.isViewer;

  $('#step-device').dataset.done = String(hasDevices);
  $('#step-device-hint').textContent = hasDevices
    ? `${state.devices.length} radio(s) added`
    : 'Start monitoring & backing up configs';
}

function node(tag, text = '', cls = '') {
  const el = document.createElement(tag);
  if (text !== '') el.textContent = text;
  if (cls) el.className = cls;
  return el;
}

function notice(message, error = false) {
  const el = $('#notice');
  if (!el) return;
  el.textContent = message;
  el.className = error ? 'statusbar-notice notice-error' : 'statusbar-notice';
}

function setStatus(selector, message, error = false) {
  const el = $(selector);
  if (!el) return;
  el.textContent = message;
  el.className = error ? 'notice-error' : 'notice-ok';
}

function setInlineError(selector, message, retryFn = null) {
  const el = $(selector);
  if (!el) return;
  el.replaceChildren();
  if (!message) {
    el.hidden = true;
    return;
  }
  el.hidden = false;
  el.append(node('span', message));
  if (retryFn) {
    const btn = node('button', 'Retry', 'button small');
    btn.type = 'button';
    btn.addEventListener('click', retryFn);
    el.append(btn);
  }
}

async function api(path, options = {}) {
  const headers = {
    ...(options.body instanceof FormData ? {} : { 'Content-Type': 'application/json' }),
    ...(options.headers || {}),
  };
  const response = await fetch(path, { credentials: 'same-origin', ...options, headers });
  const text = await response.text();
  let data = {};
  try {
    data = text ? JSON.parse(text) : {};
  } catch {
    data = { detail: text };
  }
  if (!response.ok) {
    if (response.status === 401 || (response.status === 403 && data.code !== 'arming_key_proof_required')) {
      stopFleetRefresh();
      state.wsAuthFailed = true;
    }
    const err = Error(data.detail || `Request failed (${response.status})`);
    err.status = response.status;
    err.code = data.code;
    err.http_reachable = data.http_reachable;
    err.ip = data.ip;
    throw err;
  }
  return data;
}

const json = (value) => ({ method: 'POST', body: JSON.stringify(value) });

function value(obj, ...keys) {
  for (const key of keys) {
    if (obj && obj[key] !== undefined && obj[key] !== null && obj[key] !== '') {
      return String(obj[key]);
    }
  }
  return '—';
}

function uiUrlForScheme(ip, scheme) {
  if (ip === null || ip === undefined) return null;
  const trimmed = String(ip).trim();
  if (!trimmed) return null;
  if (/[^A-Za-z0-9.:\-\[\]]/.test(trimmed)) return null;
  if (trimmed.includes('..')) return null;
  let host = trimmed;
  if (host.startsWith('[') && host.endsWith(']')) {
    if (!host.slice(1, -1).includes(':')) return null;
  } else if (host.includes(':')) {
    host = `[${host}]`;
  }
  try {
    return new URL(`${scheme}://${host}/`).href;
  } catch {
    return null;
  }
}

function safeRadioUrl(ip) {
  return uiUrlForScheme(ip, 'https');
}

function httpUiUrl(ip) {
  // Strict IP literal only: the HTTP login link must never become an
  // open redirect to a hostname or a disguised integer/hex address.
  if (ip === null || ip === undefined) return '';
  const raw = String(ip);
  if (!raw || raw !== raw.trim()) return '';
  if (raw.includes(':')) {
    const inner = raw.startsWith('[') && raw.endsWith(']') ? raw.slice(1, -1) : raw;
    if (!inner.includes(':') || !/^[0-9a-fA-F:]+$/.test(inner)) return '';
    if ((inner.match(/::/g) || []).length > 1 || inner.includes(':::')) return '';
    const groups = inner.split(':');
    if (groups.some((g) => g.length > 4)) return '';
    if (groups[0] === '' && !inner.startsWith('::')) return '';
    if (groups[groups.length - 1] === '' && !inner.endsWith('::')) return '';
    const filled = groups.filter(Boolean).length;
    if (inner.includes('::') ? filled > 7 : filled !== 8) return '';
    return `http://[${inner}]/`;
  }
  const octets = raw.split('.');
  if (octets.length !== 4) return '';
  for (const octet of octets) {
    if (!/^\d+$/.test(octet) || octet.length > 3) return '';
    if (octet.length > 1 && octet.startsWith('0')) return '';
    if (Number(octet) > 255) return '';
  }
  return `http://${raw}/`;
}

function formatTime(raw) {
  if (raw === null || raw === undefined || raw === '' || raw === '—') return '—';
  let ms;
  if (typeof raw === 'number') {
    ms = raw > 1e12 ? raw : raw * 1000;
  } else if (/^\d+$/.test(String(raw))) {
    const n = Number(raw);
    ms = n > 1e12 ? n : n * 1000;
  } else {
    ms = Date.parse(String(raw));
  }
  if (!Number.isFinite(ms)) return String(raw);
  const d = new Date(ms);
  const iso = d.toISOString().replace('T', ' ').slice(0, 16) + ' UTC';
  const diffSec = Math.round((ms - Date.now()) / 1000);
  const abs = Math.abs(diffSec);
  let rel = '';
  if (abs < 60) rel = diffSec >= 0 ? `in ${abs}s` : `${abs}s ago`;
  else if (abs < 3600) rel = diffSec >= 0 ? `in ${Math.round(abs / 60)}m` : `${Math.round(abs / 60)}m ago`;
  else if (abs < 86400) rel = diffSec >= 0 ? `in ${Math.round(abs / 3600)}h` : `${Math.round(abs / 3600)}h ago`;
  return rel ? `${iso} (${rel})` : iso;
}

function fillEmpty(body, cols, msg, actionLabel = '', actionFn = null) {
  const tr = node('tr');
  const td = node('td', '', 'empty');
  td.colSpan = cols;
  td.append(node('span', msg));
  if (actionLabel && actionFn) {
    td.append(document.createTextNode(' '));
    const btn = node('button', actionLabel, 'button primary small');
    btn.type = 'button';
    btn.addEventListener('click', actionFn);
    td.append(btn);
  }
  tr.append(td);
  body.replaceChildren(tr);
}

function setKpi(id, text, tone = '', muted = false) {
  const valueEl = $(id);
  if (!valueEl) return;
  valueEl.textContent = text;
  const card = valueEl.closest('.stat-card');
  if (!card) return;
  if (tone) card.dataset.tone = tone;
  else delete card.dataset.tone;
  card.dataset.muted = String(Boolean(muted));
}

let overview = null;
let overviewRequest = 0;

function refreshOverviewHealth() {
  const sites = state.topologySites.map((site) => [
    ...(site.aps || []), ...(site.routers || []), ...(site.switches || []),
  ]).filter((units) => units.length);
  const healthy = sites.filter((units) => units.every(isOnlineDevice)).length;
  const customers = state.devices.filter((d) => d.role === 'cpe' && isOnlineDevice(d)).length;
  const pending = state.devices.filter(isNeedsTrust).length;
  $('#overview-pins').hidden = pending === 0;
  $('#overview-pins').textContent = `${pending} to trust →`;
  $('#overview-health strong').textContent = sites.length ? `${healthy}/${sites.length}` : '—';
  $('#overview-health').classList.toggle('attention', healthy < sites.length);
  $('#overview-customers strong').textContent = customers.toLocaleString();
}

function projectNights(data, pace) {
  const { preview, windows, now_ms: now } = data;
  const duration = Math.ceil(data.seconds_per_update || 300) * 1000;
  const eligible = preview.groups.filter((group) => !group.blocked_reason)
    .reduce((total, group) => total + group.device_count, 0);
  const blocked = preview.groups.reduce((total, group) => total + group.device_count, 0) - eligible;
  let remaining = eligible;
  const nights = [];
  let finish = null;
  for (const [start, reserve] of windows) {
    if (start < preview.window.start_utc_ms) continue;
    const begin = Math.max(start, now);
    const cutoff = Math.min(reserve, start + pace * 60000);
    const capacity = Math.ceil((cutoff - begin) / duration);
    if (capacity <= 0) continue;
    const count = Math.min(remaining, capacity);
    if (nights.length < 3) nights.push({ start, count });
    remaining -= count;
    if (!remaining) {
      if (eligible) finish = begin + count * duration;
      break;
    }
  }
  return { eligible, blocked, nights, finish, duration };
}

function svgNode(tag, attrs) {
  const item = document.createElementNS('http://www.w3.org/2000/svg', tag);
  for (const [name, attr] of Object.entries(attrs)) item.setAttribute(name, attr);
  return item;
}

function renderWaveScale(win) {
  const scale = $('.wave-scale');
  scale.toggleAttribute('hidden', !win?.enabled);
  if (!win?.enabled) return;
  const hour = 3600000;
  const duration = win.window_end_utc_ms - win.start_utc_ms;
  const step = Math.ceil(duration / (5 * hour)) * hour;
  const intervals = Math.ceil(duration / step) + 2;
  const width = 94 / intervals;
  const clock = new Intl.DateTimeFormat('en-US', {
    hour: '2-digit', minute: '2-digit', hourCycle: 'h23', timeZone: win.timezone,
  });
  const band = $('#wave-window');
  band.setAttribute('x', `${3 + width}%`);
  band.setAttribute('width', `${width * duration / step}%`);
  const ticks = $('#wave-ticks');
  ticks.replaceChildren();
  for (let i = 0; i <= intervals * 4; i += 1) {
    const x = `${3 + width * i / 4}%`;
    const major = i % 4 === 0;
    ticks.append(svgNode('line', { x1: x, x2: x, y1: 20, y2: major ? 25 : 22 }));
    if (major) {
      const label = svgNode('text', { x, y: 38 });
      label.textContent = clock.format(win.start_utc_ms + (i / 4 - 1) * step).replace(/:00$/, '');
      ticks.append(label);
    }
  }
}

function renderProjection() {
  if (!overview?.preview?.window.enabled) return;
  const { preview, ramp_minutes: ramp } = overview;
  const slider = $('#overview-pace');
  const pace = Number(slider.value);
  const day = new Intl.DateTimeFormat('en-US', {
    month: 'short', day: 'numeric', timeZone: preview.window.timezone,
  });
  const { eligible, blocked, nights, finish, duration } = projectNights(overview, pace);
  const paused = state.stopStopped !== false || preview.rollout?.status === 'held';
  const finishEl = $('#overview-finish');
  finishEl.classList.toggle('has-date', Boolean(finish && !paused));
  if (finish && !paused) {
    const year = new Intl.DateTimeFormat('en-US', { year: 'numeric', timeZone: preview.window.timezone });
    finishEl.textContent = day.format(finish);
    if (year.format(finish) !== year.format(overview.now_ms)) {
      finishEl.append(node('small', year.format(finish)));
    }
  } else {
    finishEl.textContent = paused ? 'Paused' : eligible ? 'Beyond forecast'
      : blocked ? 'Blocked' : 'No eligible updates';
  }
  const win = preview.window;
  const starts = overview.windows.find(([start]) => start === win.start_utc_ms);
  const dirty = pace !== ramp[0];
  const draftCutoff = dirty
    ? Math.min(starts?.[1] ?? win.cutoff_utc_ms, win.start_utc_ms + pace * 60000)
    : win.cutoff_utc_ms;
  const fraction = (draftCutoff - win.start_utc_ms) / (win.window_end_utc_ms - win.start_utc_ms);
  const marker = `${100 * fraction}%`;
  $('#wave-starts').setAttribute('width', marker);
  $('#wave-cutoff').setAttribute('x1', marker);
  $('#wave-cutoff').setAttribute('x2', marker);
  $('#overview-window-label').textContent = win.start_utc_ms <= overview.now_ms
    ? 'Window open' : eligible && !paused ? 'Next wave' : 'Next window';
  const cutoff = new Intl.DateTimeFormat('en-US', {
    hour: '2-digit', minute: '2-digit', hourCycle: 'h23', timeZone: win.timezone,
  }).format(draftCutoff);
  $('#overview-cutoff').textContent = `${dirty ? 'Draft cutoff' : 'Cutoff'} ${cutoff}`;
  const strip = $('#overview-nights');
  strip.replaceChildren();
  $('#overview-night-card').hidden = !eligible || paused || !nights.length;
  if (!$('#overview-night-card').hidden) {
    const dates = nights.map((night) => day.format(night.start));
    const sameCount = nights.every((night) => night.count === nights[0].count);
    if (sameCount) {
      const label = node('span');
      label.append(node('strong', nights[0].count), ' updates/night');
      strip.append(label, node('span', dates.join(' · ')));
    } else {
      const counts = node('div');
      nights.forEach((night, index) => {
        const slot = node('span');
        slot.append(node('strong', night.count), node('span', dates[index]));
        counts.append(slot);
      });
      strip.append(node('span', 'Updates/night'), counts);
    }
  }
  $('#overview-limit').textContent = `${pace} min`;
  slider.setAttribute('aria-valuetext', `${pace} minutes`);
  $('#overview-save').hidden = pace === ramp[0] || slider.disabled;
  const source = overview.seconds_per_update ? 'Recent average' : 'Planning estimate';
  $('#overview-basis').textContent = `${eligible} eligible · ${blocked} blocked. ${source} of ${Math.ceil(duration / 6000) / 10} min per device. Assumes approval for each window and no failures. Each automatic plan uses the first time limit and updates one device at a time.`;
  const review = $('#overview-review');
  const count = blocked ? `${blocked} blocked` : '';
  review.querySelector('strong').textContent = count;
  review.classList.toggle('attention', blocked > 0);
  review.setAttribute('aria-label', `${count} Review plan`.trim());
}

function renderOverviewPlan() {
  const { preview, ramp_minutes: ramp } = overview;
  const win = preview?.window;
  renderWaveScale(win);
  $('#overview-projection').hidden = !win?.enabled;
  $('#overview-timing').hidden = false;
  $('#overview-date').textContent = '';
  $('#overview-nights').replaceChildren();
  if (!win?.enabled) {
    $('#overview-window-label').textContent = 'Maintenance';
    $('#overview-time').textContent = win ? 'Schedule off' : 'Check schedule';
    $('#overview-cutoff').textContent = 'Open settings →';
    return;
  }
  const time = formatWindow(win.start_utc_ms, win.window_end_utc_ms, win.cutoff_utc_ms, win.timezone);
  const [date, range] = time.range.split(' · ');
  $('#overview-date').textContent = date;
  $('#overview-time').textContent = range;
  const slider = $('#overview-pace');
  slider.max = ramp[1] ?? 120;
  slider.value = ramp[0];
  slider.disabled = Boolean(preview.rollout) || Number(slider.max) <= 30;
  $('#overview-lock').textContent = preview.rollout ? 'Plan created. Review it before changing timing.'
    : slider.disabled ? 'The second window caps the first at 30 minutes.' : '';
  renderProjection();
}

function renderHistory() {
  if (!overview) return;
  const metrics = $$('#overview-metrics button');
  const column = metrics.findIndex((button) => button.getAttribute('aria-pressed') === 'true') + 1;
  const days = Number($('#overview-period [aria-pressed="true"]').value);
  const compare = $('#overview-compare').checked;
  const count = days === 1 ? 24 : days;
  const step = days === 1 ? 3600000 : 86400000;
  const current = new Date(overview.now_ms);
  const previous = new Date(current);
  previous.setUTCFullYear(previous.getUTCFullYear() - 1);
  if (previous.getUTCMonth() !== current.getUTCMonth()) previous.setUTCDate(0);
  const aggregate = (end) => {
    const start = Math.floor(end / step) * step - (count - 1) * step;
    const values = Array(count).fill(0);
    for (const row of overview.hourly) {
      const time = row[0] * 1000;
      if (time >= start && time <= end) values[Math.floor((time - start) / step)] += row[column];
    }
    return { start, values, total: values.reduce((sum, n) => sum + n, 0) };
  };
  const series = aggregate(current);
  const prior = compare ? aggregate(previous) : null;
  const chart = $('#overview-chart');
  const readout = (index) => {
    const stamp = new Date(series.start + index * step);
    const date = days === 1 ? stamp.toISOString().slice(11, 16)
      : stamp.toLocaleDateString('en-US', { month: 'short', day: 'numeric', timeZone: 'UTC' });
    $('#overview-total').textContent = index === null ? series.total.toLocaleString()
      : `${series.values[index]} · ${date} UTC`;
    $('#overview-prior').textContent = prior
      ? `${index === null ? prior.total.toLocaleString() : prior.values[index]} last year` : '';
  };
  readout(null);
  if (!series.total && !prior?.total) {
    chart.replaceChildren(node('p', 'No recorded activity in this period.', 'subcopy'));
    return;
  }
  const max = Math.max(...series.values, ...(prior?.values || []));
  const bars = svgNode('svg', {
    viewBox: '0 0 600 160', preserveAspectRatio: 'none', 'aria-hidden': 'true', class: 'overview-bars',
  });
  const x = (index) => 5 + index * 590 / (count - 1);
  const y = (value) => 154 - 146 * value / max;
  for (const level of [0, max / 2, max]) {
    bars.append(svgNode('path', { d: `M5 ${y(level)}h590`, class: 'history-guide' }));
  }
  for (const line of [prior, series]) {
    if (!line) continue;
    const path = line.values.map((n, i) => `${i ? 'L' : 'M'}${x(i)} ${y(n)}`).join(' ');
    if (line === series) bars.append(svgNode('path', { d: path + 'V154H5Z', class: 'history-fill' }));
    bars.append(svgNode('path', { d: path, class: line === series ? 'history-line' : 'history-prior' }));
  }
  const cursor = svgNode('path', { class: 'history-cursor' });
  bars.append(cursor);
  const inspect = node('input');
  inspect.type = 'range';
  inspect.min = 0;
  inspect.max = count - 1;
  inspect.value = count - 1;
  inspect.setAttribute('aria-label', 'Inspect activity by ' + (days === 1 ? 'hour' : 'day'));
  function select(index) {
    readout(index);
    cursor.setAttribute('d', index === null ? '' : `M${x(index)} 0v160`);
    inspect.setAttribute('aria-valuetext', $('#overview-total').textContent + ' ' + $('#overview-prior').textContent);
  }
  inspect.addEventListener('input', () => select(Number(inspect.value)));
  inspect.addEventListener('focus', () => select(Number(inspect.value)));
  inspect.addEventListener('blur', () => select(null));
  const labels = node('div', '', 'overview-line');
  const start = new Date(series.start);
  labels.append(node('span', days === 1 ? start.toISOString().slice(11, 16) + ' UTC'
    : start.toLocaleDateString('en-US', { month: 'short', day: 'numeric', timeZone: 'UTC' })), node('span', 'Now'));
  const scale = node('div', '', 'history-scale');
  scale.setAttribute('aria-hidden', 'true');
  scale.append(node('span', max.toLocaleString()), node('span', '0'));
  chart.replaceChildren(scale, bars, inspect, labels);
}

async function loadOverview() {
  const request = ++overviewRequest;
  overview = null;
  $('#overview-data').hidden = true;
  $('#overview-timing').hidden = true;
  setInlineError('#overview-error', '');
  setInlineError('#overview-save-error', '');
  const status = $('#overview-status');
  if (state.meRole !== 'admin') {
    status.textContent = 'Only admins can view the rollout plan and activity.';
    return;
  }
  status.textContent = 'Checking schedule…';
  try {
    const [data, plan] = await Promise.all([
      api('/api/firmware/overview'),
      api('/api/firmware/plan-preview').catch((error) => {
        if (error.status !== 409) throw error;
        return null;
      }),
    ]);
    if (request !== overviewRequest || state.activeTab !== 'overview') return;
    if (plan?.window.enabled && (!data.ramp_minutes?.length
      || !data.windows.some(([start]) => start === plan.window.start_utc_ms))) {
      throw new Error('The schedule changed. Refresh to see the next window.');
    }
    overview = { ...data, preview: plan };
    status.textContent = '';
    if (!plan) setInlineError('#overview-error', 'Check the schedule and plan in Settings.', loadOverview);
    renderOverviewPlan();
    renderHistory();
    $('#overview-data').hidden = false;
  } catch (error) {
    if (request !== overviewRequest) return;
    overview = null;
    status.textContent = '';
    setInlineError('#overview-error', error.message, loadOverview);
  }
}

function bindOverview() {
  $('#overview-health').addEventListener('click', () => {
    switchTab('fleet');
    setFleetStatus('all');
  });
  $('#overview-customers').addEventListener('click', () => $('#overview-health').click());
  $('#overview-pins').addEventListener('click', () => $('#kpi-pins').closest('button').click());
  $('#overview-drift').addEventListener('click', () => $('#kpi-drift').closest('button').click());
  $('#overview-timing').addEventListener('click', () => {
    switchTab('settings');
    focusField('#settings-form [name="schedule_enabled"]');
  });
  $('#overview-review').addEventListener('click', () => switchTab('firmware'));
  $('#overview-pace').addEventListener('input', renderProjection);
  $('#overview-save').addEventListener('click', () => {
    const draft = overview;
    const pace = Number($('#overview-pace').value);
    openConfirm('Save first-window limit?', `Allow new starts for up to ${pace} minutes. This does not arm a rollout.`,
      'Save limit', async () => {
        if (!draft || draft !== overview || state.meRole !== 'admin') return;
        const button = $('#overview-save');
        button.disabled = true;
        try {
          const [latest, currentPlan] = await Promise.all([
            api('/api/settings'), api('/api/firmware/plan-preview'),
          ]);
          if (draft !== overview || currentPlan.rollout || !currentPlan.window.enabled
            || currentPlan.window.start_utc_ms !== draft.preview.window.start_utc_ms
            || currentPlan.window.window_end_utc_ms !== draft.preview.window.window_end_utc_ms) {
            throw new Error('The plan changed. Refresh before saving.');
          }
          const saved = JSON.parse(latest.settings.firmware_window_ramp_minutes);
          if (JSON.stringify(saved) !== JSON.stringify(draft.ramp_minutes)) {
            throw new Error('The pace changed. Refresh before saving.');
          }
          const payload = { firmware_window_ramp_minutes: [pace, ...saved.slice(1)] };
          await api('/api/settings', { method: 'PUT', body: JSON.stringify(payload) });
          notice('First-window limit saved.');
          if (state.activeTab === 'overview') await loadOverview();
        } catch (error) {
          setInlineError('#overview-save-error', error.message, loadOverview);
        } finally {
          button.disabled = false;
        }
      });
  });
  for (const group of $$('.overview-options')) {
    for (const button of group.children) {
      button.addEventListener('click', () => {
        for (const option of group.children) option.setAttribute('aria-pressed', String(option === button));
        renderHistory();
      });
    }
  }
  $('#overview-compare').addEventListener('change', renderHistory);
}

function switchTab(name) {
  state.activeTab = name;
  if (name === 'overview') {
    loadOverview();
    loadDrift();
  }
  for (const btn of $$('.tab')) {
    const active = btn.dataset.tab === name;
    btn.setAttribute('aria-selected', String(active));
  }
  for (const panel of $$('.tab-panel')) {
    panel.hidden = panel.id !== `panel-${name}`;
  }
  // Open each tab at the top, not at the last tab's scroll offset.
  window.scrollTo(0, 0);
  updateFleetAutoRefresh();
  if (name === 'settings') loadSettingsTab();
  if (name === 'firmware') loadFirmwareTab();
}

const MAX_FLEET_REFRESH_TICKS = 20;

function deviceIsDiscovering(d) {
  const status = value(d, 'measured_status', 'status').toLowerCase();
  return Boolean(
    d.pinned
    && !d.last_error
    && !d.pending_fingerprint
    && ((status !== 'online' && !d.last_seen_at && !d.last_seen)
      || value(d, 'vendor').toLowerCase() === 'unknown'),
  );
}

function fleetNeedsRefresh() {
  return state.devices.some((d) => {
    const status = value(d, 'measured_status', 'status').toLowerCase();
    return Boolean(
      d.pending_fingerprint
      || (d.pinned && !d.last_error && ((status !== 'online' && !d.last_seen_at && !d.last_seen)
        || value(d, 'vendor').toLowerCase() === 'unknown')),
    );
  });
}

function resetFleetRefreshTicks() {
  state.fleetRefreshTicks = 0;
}

function stopFleetRefresh() {
  if (state.fleetRefreshTimer) {
    window.clearInterval(state.fleetRefreshTimer);
    state.fleetRefreshTimer = null;
  }
}

function wsIsOpen() {
  return Boolean(state.ws && state.ws.readyState === WebSocket.OPEN);
}

function updateFleetAutoRefresh() {
  const wanted = state.activeTab === 'fleet' && !document.hidden && fleetNeedsRefresh()
    && !wsIsOpen()
    && state.fleetRefreshTicks < MAX_FLEET_REFRESH_TICKS;
  if (wanted && !state.fleetRefreshTimer) {
    state.fleetRefreshTimer = window.setInterval(() => {
      if (state.activeTab !== 'fleet' || document.hidden) {
        updateFleetAutoRefresh();
        return;
      }
      state.fleetRefreshTicks += 1;
      if (state.fleetRefreshTicks >= MAX_FLEET_REFRESH_TICKS) {
        stopFleetRefresh();
        return;
      }
      loadFleet();
    }, 3000);
  } else if (!wanted) {
    stopFleetRefresh();
  }
}

function openConfirm(title, message, acceptLabel, onConfirm) {
  $('#confirm-title').textContent = title;
  $('#confirm-message').textContent = message;
  $('#confirm-accept').textContent = acceptLabel;
  state.confirmCallback = onConfirm;
  $('#confirm-dialog').showModal();
}

function display(val) {
  if (val === null || val === undefined) return '—';
  if (typeof val === 'object' && val.secret) return 'Secret reference';
  return typeof val === 'string' ? val : JSON.stringify(val);
}

function siteNameById(id) {
  const match = state.sites.find((s) => String(s.id) === String(id));
  return match ? match.name : (id ? `Site ${id}` : '—');
}

function updateFreshness() {
  const el = $('#bar-freshness');
  if (el) el.textContent = `Updated ${new Date().toISOString().slice(11, 19)} UTC`;
}

function setLivePill(open) {
  const pill = $('#live-pill');
  if (!pill) return;
  pill.textContent = open ? 'Live' : 'Reconnecting…';
  pill.dataset.state = open ? 'open' : 'closed';
}

function scheduleLiveRefresh() {
  if (state.wsRefreshTimer) window.clearTimeout(state.wsRefreshTimer);
  state.wsRefreshTimer = window.setTimeout(() => {
    state.wsRefreshTimer = null;
    loadFleet();
  }, 250);
}

function scheduleWsReconnect() {
  if (state.wsDisabled || state.wsAuthFailed) return;
  if (state.wsReconnectTimer) return;
  const delay = state.wsRetryMs;
  state.wsRetryMs = Math.min(30000, state.wsRetryMs * 2);
  state.wsReconnectTimer = window.setTimeout(() => {
    state.wsReconnectTimer = null;
    connectLiveWs();
  }, delay);
}

function connectLiveWs() {
  if (state.wsDisabled || state.wsAuthFailed) return;
  if (wsIsOpen() || (state.ws && state.ws.readyState === WebSocket.CONNECTING)) return;
  state.wsGotInitialSnapshot = false;
  state.wsConnectedAt = null;
  const proto = location.protocol === 'https:' ? 'wss:' : 'ws:';
  let socket;
  try {
    socket = new WebSocket(`${proto}//${location.host}/ws`);
  } catch {
    setLivePill(false);
    scheduleWsReconnect();
    return;
  }
  state.ws = socket;
  socket.addEventListener('open', () => {
    state.wsRetryMs = 1000;
    state.wsGotInitialSnapshot = false;
    state.wsConnectedAt = Date.now();
    setLivePill(true);
    stopFleetRefresh();
  });
  socket.addEventListener('message', (ev) => {
    try {
      const msg = JSON.parse(ev.data);
      if (msg.type === 'topology_update' && !state.wsGotInitialSnapshot) {
        state.wsGotInitialSnapshot = true;
        return;
      }
      if (['topology_update', 'topology.changed', 'status.changed'].includes(msg.type)) {
        scheduleLiveRefresh();
      }
    } catch {
      // Ignore malformed frames; the bounded poll fallback still runs.
    }
  });
  socket.addEventListener('close', () => {
    if (state.ws === socket) state.ws = null;
    setLivePill(false);
    scheduleWsReconnect();
    updateFleetAutoRefresh();
  });
  socket.addEventListener('error', () => {
    try { socket.close(); } catch { /* close handler schedules reconnect */ }
  });
}

const NOT_MANAGEABLE_ERRORS = new Set([
  'https_disabled',
  // A changed certificate with no pending fingerprint has no actionable
  // Trust button yet; it is not manageable until the next poll captures one.
  // With a pending fingerprint, isNeedsTrust(d) takes precedence instead.
  'certificate_changed',
  'invalid_tls',
  'authentication_failed',
  'identity_mismatch',
  'invalid_response',
  'response_too_large',
]);

// Bucket precedence, shared with deviceStatusInfo(d): needs trust first,
// then not manageable, then online, then discovering/offline. A changed
// certificate joins Needs trust only with a pending fingerprint, so its
// row keeps an actionable Trust button instead of a dead end.
function isNeedsTrust(d) {
  return Boolean(d.pending_fingerprint) || (d.last_error === 'trust_pending' && !d.pinned);
}

function isNotManageable(d) {
  return !isNeedsTrust(d) && NOT_MANAGEABLE_ERRORS.has(d.last_error);
}

function isOnlineDevice(d) {
  const status = value(d, 'measured_status', 'status').toLowerCase();
  return status === 'online' && !isNeedsTrust(d) && !isNotManageable(d);
}

function isOffline(d) {
  // Truly unreachable only: reachable-but-unmanageable and needs-trust
  // devices responded on the network, so they are never Offline.
  return !isOnlineDevice(d) && !isNeedsTrust(d) && !isNotManageable(d);
}

function deviceStatusInfo(d) {
  const status = value(d, 'measured_status', 'status').toLowerCase();
  // Exact bucket precedence: needs trust, not manageable, online,
  // discovering, offline. Keep this order in sync with the helpers above.
  if (isNeedsTrust(d)) {
    if (d.last_error === 'certificate_changed') {
      return {
        key: 'cert-changed',
        label: 'Cert changed',
        title: 'Device is reachable, but its TLS certificate changed since it was trusted. Verify the new certificate, then trust it again.',
      };
    }
    return { key: 'warn', label: 'needs trust' };
  }
  if (isNotManageable(d)) {
    if (d.last_error === 'https_disabled') {
      return {
        key: 'https-off',
        label: 'HTTPS off',
        title: 'HTTPS disabled \u2014 HTTP port 80 is reachable. Open HTTP login to enable HTTPS.',
      };
    }
    if (d.last_error === 'certificate_changed') {
      return {
        key: 'cert-changed',
        label: 'Cert changed',
        title: 'Certificate changed; waiting for next poll to capture the new fingerprint.',
      };
    }
    if (d.last_error === 'invalid_tls') {
      return {
        key: 'not-manageable',
        label: 'TLS cert rejected',
        title: 'Device responded on HTTPS, but its TLS certificate was rejected (weak key or invalid cert).',
      };
    }
    if (d.last_error === 'authentication_failed') {
      return {
        key: 'not-manageable',
        label: 'Auth failed',
        title: 'Device is reachable, but Manager login failed. Update credentials in Edit.',
      };
    }
    if (d.last_error === 'identity_mismatch') {
      return {
        key: 'not-manageable',
        label: 'Identity mismatch',
        title: 'Device is reachable, but its reported model, role, or hardware identity did not match.',
      };
    }
    if (d.last_error === 'invalid_response' || d.last_error === 'response_too_large') {
      return {
        key: 'not-manageable',
        label: 'Unrecognized API',
        title: 'Device is reachable over HTTPS, but its response could not be parsed.',
      };
    }
  }
  if (isOnlineDevice(d)) return { key: 'good', label: 'online' };
  if (deviceIsDiscovering(d)) return { key: 'warn', label: 'discovering…' };
  if (status === 'unknown' || status === 'offline' || status === '—') {
    return { key: 'offline', label: 'offline' };
  }
  return { key: 'bad', label: status };
}

function statusDot(info) {
  const dot = node('span', '', `status-dot dot-${info.key}`);
  dot.setAttribute('aria-hidden', 'true');
  return dot;
}

function worstDeviceHealth(devices) {
  const rank = { good: 0, warn: 1, 'https-off': 2, 'not-manageable': 2, 'cert-changed': 2, offline: 2, bad: 3 };
  const label = { good: 'healthy', warn: 'needs attention', 'https-off': 'HTTPS off', 'not-manageable': 'not manageable', 'cert-changed': 'cert changed', offline: 'offline', bad: 'offline or error' };
  let worst = { key: 'good', label: 'healthy' };
  for (const d of devices) {
    const info = deviceStatusInfo(d);
    if (rank[info.key] > rank[worst.key]) worst = { key: info.key, label: label[info.key] };
  }
  return worst;
}

function applyViewerGating() {
  const viewer = state.meRole !== 'admin' && state.meRole !== 'operator';
  state.isViewer = viewer;
  const banner = $('#viewer-banner');
  if (banner) banner.hidden = !viewer;
  for (const sel of ['#open-device-dialog', '#open-site-dialog', '#stop-action', '#step-device-go', '#step-yubikey-go', '#step-recovery-go', '#recovery-setup-btn', '#backup-create']) {
    const el = $(sel);
    if (el) el.hidden = viewer;
  }
  const stopResume = $('#stop-resume');
  if (stopResume && viewer) stopResume.hidden = true;
  for (const sel of ['#firmware-upload', '#firmware-approve', '#rollout-create', '#config-preview', '#key-register', '#arm-work', '#recovery-verify-form']) {
    const form = $(sel);
    if (!form) continue;
    for (const el of form.querySelectorAll('button, input, select, textarea')) {
      el.disabled = viewer || (['#key-register', '#arm-work'].includes(sel) && state.meRole !== 'admin');
    }
  }
  if (state.devices.length) renderFleet();
}

async function loadIdentity() {
  try {
    const me = await api('/api/users/me');
    $('#signed-in').textContent = me.username;
    $('#role').textContent = me.role;
    $('#role').dataset.role = me.role;
    state.meRole = me.role;
    state.meUsername = me.username;
    applyViewerGating();
    applySettingsGating();
  } catch (e) {
    state.meRole = null;
    state.meUsername = null;
    state.isViewer = true;
    applyViewerGating();
    applySettingsGating();
    notice(e.message, true);
  }
}

async function loadStop() {
  try {
    const stop = await api('/api/config/stop');
    const stopped = Boolean(stop.stopped);
    const banner = $('#stop-banner');
    banner.dataset.stopped = String(stopped);
    $('#stop-state').textContent = stopped
      ? `Active: ${stop.reason || 'No reason supplied'}. New fleet writes are halted.`
      : 'Clear. Approved and armed work can run.';
    const pill = $('#stop-pill');
    pill.textContent = stopped ? '■ Stopped' : '● Clear';
    pill.className = stopped ? 'pill danger' : 'pill online';
    state.stopStopped = stopped;
    if (state.activeTab === 'overview') renderProjection();
    const resumeBtn = $('#stop-resume');
    if (resumeBtn) resumeBtn.hidden = !stopped || state.isViewer;
    const actionBtn = $('#stop-action');
    actionBtn.textContent = stopped ? 'Resume operations' : 'Global Stop';
    actionBtn.disabled = false;
    $('#bar-stop-dot').className = stopped ? 'dot danger' : 'dot online';
    $('#bar-stop-text').textContent = stopped
      ? `Global Stop ACTIVE: ${stop.reason || 'Halted'}`
      : 'Global Stop: Clear';
  } catch (e) {
    state.stopStopped = null;
    if (state.activeTab === 'overview') renderProjection();
    $('#stop-state').textContent = `Could not read stop state: ${e.message}`;
  }
}

async function loadRecovery() {
  const panel = $('#recovery-panel');
  try {
    const res = await api('/api/recovery/status');
    state.recoveryVerified = res.status === 'verified';
    updateOnboarding();
    if (res.status === 'verified') {
      panel.hidden = true;
      return;
    }
    panel.hidden = false;
    if (res.status === 'unverified') {
      $('#recovery-copy').textContent = 'You created a backup password, but haven\'t confirmed it yet. Paste it below to unlock radio logins, or create a new one.';
      $('#recovery-setup-btn').textContent = 'Create a new backup password';
      $('#recovery-verify-form').hidden = false;
    } else {
      $('#recovery-copy').textContent = 'Create a 1-time backup password so Manager can safely encrypt radio logins and restore them if you move servers.';
      $('#recovery-setup-btn').textContent = 'Create backup password';
      $('#recovery-verify-form').hidden = true;
    }
  } catch {
    panel.hidden = true;
  }
}

function populateSiteSelectors() {
  const filter = $('#fleet-site-filter');
  const prevFilter = filter.value;
  filter.replaceChildren(node('option', 'All sites'));
  filter.firstChild.value = 'all';

  const stdScope = $('#standards-scope');
  const prevScope = stdScope.value || 'global:all';
  stdScope.replaceChildren(node('option', 'Global'));
  stdScope.firstChild.value = 'global:all';

  for (const s of state.sites) {
    const opt1 = node('option', s.name);
    opt1.value = String(s.id);
    filter.append(opt1);

    const opt3 = node('option', `Site: ${s.name}`);
    opt3.value = `site:${s.id}`;
    stdScope.append(opt3);
  }
  if (Array.from(filter.options).some((o) => o.value === prevFilter)) filter.value = prevFilter;
  if (Array.from(stdScope.options).some((o) => o.value === prevScope)) stdScope.value = prevScope;

  const rolloutFilter = $('#rollout-site-filter');
  if (rolloutFilter) {
    const prevRollout = rolloutFilter.value || 'all';
    rolloutFilter.replaceChildren(node('option', 'All sites'));
    rolloutFilter.firstChild.value = 'all';
    for (const s of state.sites) {
      const opt = node('option', s.name);
      opt.value = String(s.id);
      rolloutFilter.append(opt);
    }
    if (Array.from(rolloutFilter.options).some((o) => o.value === prevRollout)) {
      rolloutFilter.value = prevRollout;
    }
  }
}

function populateConfigTarget() {
  const levelSelect = $('#config-preview [name=level]');
  const targetSelect = $('#config-target');
  const wrap = $('#config-target-wrap');
  if (!levelSelect || !targetSelect || !wrap) return;
  const level = levelSelect.value;
  const prev = targetSelect.value;
  wrap.hidden = level === 'global';
  targetSelect.replaceChildren();
  const addOpt = (valueVal, label) => {
    const opt = node('option', label);
    opt.value = valueVal;
    targetSelect.append(opt);
  };
  if (level === 'global') {
    addOpt('all', 'All radios');
  } else if (level === 'site') {
    for (const s of state.sites) addOpt(String(s.id), s.name);
    if (!state.sites.length) addOpt('', 'No sites loaded');
  } else if (level === 'ap' || level === 'cpe') {
    const matching = state.devices.filter((d) => String(d.role || '').toLowerCase() === level);
    const pool = matching.length ? matching : state.devices.filter((d) => d.id);
    for (const d of pool) {
      addOpt(String(d.id), `${d.ip} · ${value(d, 'vendor')} ${value(d, 'model')}`);
    }
    if (!pool.length) addOpt('', 'No radios loaded');
  } else if (level === 'vendor') {
    const vendors = [...new Set(state.devices.map((d) => d.vendor).filter(Boolean))];
    const pool = vendors.length ? vendors : ['tachyon', 'cambium', 'ubiquiti'];
    for (const v of pool) addOpt(v, v);
  } else if (level === 'model') {
    const seen = new Set();
    for (const d of state.devices) {
      if (!d.vendor || !d.model) continue;
      const encoded = `${String(d.vendor).replace(/%/g, '%25').replace(/:/g, '%3A')}:${d.model}`;
      if (seen.has(encoded)) continue;
      seen.add(encoded);
      addOpt(encoded, `${d.vendor} ${d.model}`);
    }
    if (!seen.size) addOpt('', 'No radios loaded');
  }
  if (Array.from(targetSelect.options).some((o) => o.value === prev)) {
    targetSelect.value = prev;
  }
}

function renderRolloutDevices() {
  const box = $('#rollout-devices');
  if (!box) return;
  const siteFilter = $('#rollout-site-filter') ? $('#rollout-site-filter').value : 'all';
  const filtered = state.devices.filter(
    (d) => siteFilter === 'all' || String(d.site_id) === siteFilter,
  );
  box.replaceChildren();
  if (!filtered.length) {
    box.append(node('p', 'No radios loaded yet. Add a radio on the Fleet tab first.', 'subcopy'));
    return;
  }
  for (const d of filtered) {
    if (!d.id) continue;
    const label = node('label');
    const checkbox = document.createElement('input');
    checkbox.type = 'checkbox';
    checkbox.name = 'device_ids';
    checkbox.value = String(d.id);
    label.append(checkbox);
    label.append(document.createTextNode(` ${d.ip} · ${value(d, 'vendor')} ${value(d, 'model')} · ${siteNameById(d.site_id)}`));
    box.append(label);
  }
}

const SENSITIVE_KEY_RE = /password|secret|token|credential|private|psk|community|auth_key|private_key/i;

function redactConfig(val) {
  if (Array.isArray(val)) return val.map(redactConfig);
  if (val && typeof val === 'object') {
    const out = {};
    for (const [k, v] of Object.entries(val)) {
      out[k] = SENSITIVE_KEY_RE.test(k) ? 'Redacted' : redactConfig(v);
    }
    return out;
  }
  return val;
}

function redactDiffLine(line) {
  return String(line).replace(
    /("[A-Za-z0-9_-]*(?:password|secret|token|psk|community|auth_key|private_key|credential|private)[A-Za-z0-9_-]*"\s*[:=]\s*|(?:password|secret|token|psk|community|auth_key|private_key|credential|private)[A-Za-z0-9_-]*\s*[:=]\s*)("[^"]*"|'[^']*'|[^\s,;]+)/gi,
    '$1Redacted',
  );
}

function redactDiffLines(lines) {
  return (lines || []).map(redactDiffLine);
}

let configViewSeq = 0;

function snapshotLabel(item) {
  return `Backup #${value(item, 'id')} · ${formatTime(item.captured_at)}`;
}

function renderDiffLines(diffEl, lines) {
  diffEl.replaceChildren();
  for (const line of redactDiffLines(lines)) {
    const cls = line.startsWith('+') ? 'diff-add' : line.startsWith('-') ? 'diff-remove' : 'diff-context';
    diffEl.append(node('div', line, `diff-line ${cls}`));
  }
}

async function loadConfigDiff() {
  const view = state.configView;
  if (!view) return;
  const seq = ++configViewSeq;
  const diffEl = $('#config-view-diff');
  const a = $('#config-diff-a') ? $('#config-diff-a').value : '';
  const b = $('#config-diff-b') ? $('#config-diff-b').value : '';
  if (!a || !b) {
    diffEl.textContent = 'Pick two snapshots to compare.';
    return;
  }
  diffEl.textContent = 'Loading diff…';
  try {
    const diff = await api(`/api/configs/${view.encIp}/diff?a=${encodeURIComponent(a)}&b=${encodeURIComponent(b)}`);
    if (seq !== configViewSeq || !$('#config-view-dialog').open) return;
    if (diff.identical || !(diff.diff_lines || []).length) {
      diffEl.replaceChildren(node('div', 'No differences between the selected backups.', 'diff-line diff-context'));
    } else {
      renderDiffLines(diffEl, diff.diff_lines);
    }
  } catch (e) {
    if (seq !== configViewSeq || !$('#config-view-dialog').open) return;
    diffEl.textContent = `Could not load diff: ${e.message}`;
  }
}

async function openConfigView(ip) {
  const seq = ++configViewSeq;
  const dialog = $('#config-view-dialog');
  const meta = $('#config-view-meta');
  const historyBox = $('#config-view-history');
  const latestEl = $('#config-view-latest');
  const diffEl = $('#config-view-diff');
  meta.textContent = `Loading backed-up config for ${ip}…`;
  historyBox.replaceChildren();
  latestEl.textContent = 'Loading…';
  diffEl.textContent = 'Loading…';
  const diffControls = $('#config-view-diff-controls');
  if (diffControls) diffControls.hidden = true;
  state.configView = null;
  dialog.showModal();
  const encIp = encodeURIComponent(ip);
  let history = [];
  try {
    const result = await api(`/api/configs/${encIp}`);
    if (seq !== configViewSeq || !dialog.open) return;
    history = result.history || [];
  } catch (e) {
    meta.textContent = `Could not load backup history for ${ip}: ${e.message}`;
  }
  historyBox.replaceChildren();
  if (!history.length) {
    historyBox.append(node('p', 'No backed-up config snapshots yet.', 'subcopy'));
  } else {
    for (const item of history) {
      historyBox.append(
        node('div', `Backup #${value(item, 'id')} · ${formatTime(item.captured_at)} · ${value(item, 'config_hash')}`, 'item'),
      );
    }
  }
  if (history.length > 0) {
    try {
      const latest = await api(`/api/configs/${encIp}/latest`);
      if (seq !== configViewSeq || !dialog.open) return;
      latestEl.textContent = JSON.stringify(redactConfig(latest.config_json ?? latest), null, 2);
      meta.textContent = `Backed-up config for ${ip} · latest backup #${value(latest, 'id')} · ${formatTime(latest.captured_at)}`;
    } catch (e) {
      latestEl.textContent = 'No backed-up config found for this radio yet.';
      meta.textContent = `Could not load the latest backed-up config for ${ip}: ${e.message}. Showing backup history.`;
    }
  } else {
    latestEl.textContent = 'No backed-up config found for this radio yet.';
    meta.textContent = `No backed-up config for ${ip} yet.`;
  }
  state.configView = { ip, encIp, history };
  if (history.length >= 2) {
    const wrap = $('#config-view-diff-controls');
    if (wrap) wrap.hidden = false;
    const fill = (sel, selected) => {
      if (!sel) return;
      sel.replaceChildren();
      for (const item of history) {
        const opt = node('option', snapshotLabel(item));
        opt.value = String(item.id);
        sel.append(opt);
      }
      sel.value = String(selected);
    };
    fill($('#config-diff-a'), history[history.length - 1].id);
    fill($('#config-diff-b'), history[0].id);
    await loadConfigDiff();
  } else {
    diffEl.textContent = 'Diff needs at least two backups.';
  }
}

function updateFleetChips() {
  const counts = { all: state.devices.length, online: 0, pending_pin: 0, not_manageable: 0, offline: 0 };
  for (const d of state.devices) {
    if (isOnlineDevice(d)) counts.online += 1;
    else if (isNeedsTrust(d)) counts.pending_pin += 1;
    else if (isNotManageable(d)) counts.not_manageable += 1;
    else counts.offline += 1;
  }
  const current = state.fleetStatus;
  for (const btn of $$('[data-fleet-chip]')) {
    const key = btn.dataset.fleetChip;
    btn.setAttribute('aria-pressed', String(current === key));
    const countEl = $(`#chip-count-${key}`);
    if (countEl) countEl.textContent = String(counts[key] ?? 0);
  }
}

const FLEET_COLS = 8;

function setFleetStatus(status) {
  state.fleetStatus = status || 'all';
  renderFleet();
}

// One reusable row-actions popover (top layer, so the table scroll box
// does not clip it). Uses the disclosure pattern: Tab moves between items.
const rowMenu = { trigger: null, key: null };

function closeRowMenu() {
  const menu = $('#row-menu');
  if (menu && menu.matches(':popover-open')) menu.hidePopover();
}

function placeRowMenu() {
  const menu = $('#row-menu');
  if (!menu || !rowMenu.trigger || !rowMenu.trigger.isConnected) return;
  const r = rowMenu.trigger.getBoundingClientRect();
  const w = menu.offsetWidth;
  const h = menu.offsetHeight;
  const pad = 8;
  const left = Math.max(pad, Math.min(r.right - w, window.innerWidth - w - pad));
  let top = r.bottom + 4;
  if (top + h > window.innerHeight - pad) top = Math.max(pad, r.top - h - 4);
  menu.style.left = `${Math.round(left)}px`;
  menu.style.top = `${Math.round(top)}px`;
}

function openRowMenu(trigger, key, items) {
  const menu = $('#row-menu');
  if (!menu || typeof menu.showPopover !== 'function') return;
  if (rowMenu.trigger === trigger && menu.matches(':popover-open')) {
    menu.hidePopover();
    return;
  }
  closeRowMenu();
  menu.replaceChildren();
  for (const item of items) {
    if (item.separator) {
      const sep = node('div', '', 'row-menu-sep');
      sep.setAttribute('aria-hidden', 'true');
      menu.append(sep);
      continue;
    }
    const el = item.href
      ? node('a', item.label, 'row-menu-item')
      : node('button', item.label, `row-menu-item${item.danger ? ' danger' : ''}`);
    if (item.href) {
      el.setAttribute('href', item.href);
      el.setAttribute('title', item.href);
      el.setAttribute('rel', 'noopener noreferrer');
      el.setAttribute('target', '_blank');
    } else {
      el.type = 'button';
    }
    el.addEventListener('click', () => {
      const back = rowMenu.trigger;
      menu.hidePopover();
      if (back && back.isConnected) back.focus();
      if (item.run) item.run();
    });
    menu.append(el);
  }
  menu.setAttribute('aria-label', trigger.getAttribute('aria-label') || 'Row actions');
  rowMenu.trigger = trigger;
  rowMenu.key = key;
  menu.showPopover();
  placeRowMenu();
  trigger.setAttribute('aria-expanded', 'true');
  const first = menu.querySelector('.row-menu-item');
  if (first) first.focus();
}

function bindRowMenu() {
  const menu = $('#row-menu');
  if (!menu) return;
  menu.addEventListener('toggle', (ev) => {
    if (ev.newState !== 'closed') return;
    const trigger = rowMenu.trigger;
    rowMenu.trigger = null;
    rowMenu.key = null;
    if (!trigger) return;
    trigger.setAttribute('aria-expanded', 'false');
    const active = document.activeElement;
    if (trigger.isConnected && (!active || active === document.body || menu.contains(active))) trigger.focus();
  });
  window.addEventListener('scroll', (ev) => {
    if (!menu.contains(ev.target)) closeRowMenu();
  }, { capture: true, passive: true });
  window.addEventListener('resize', closeRowMenu, { passive: true });
}

function rowMenuTrigger(d, items) {
  const key = String(d.id ?? d.ip);
  const btn = node('button', '⋯', 'button icon row-menu-trigger');
  btn.type = 'button';
  btn.dataset.menuKey = key;
  btn.setAttribute('aria-label', `More actions for ${value(d, 'ip', 'name', 'id')}`);
  btn.setAttribute('aria-controls', 'row-menu');
  btn.setAttribute('aria-expanded', 'false');
  btn.addEventListener('click', () => openRowMenu(btn, key, items));
  return btn;
}

function siteHeaderRow(entry) {
  const tr = node('tr', '', 'site-row');
  const th = document.createElement('th');
  th.colSpan = FLEET_COLS;
  th.scope = 'row';
  th.className = 'site-header-cell';
  const btn = node('button', entry.expanded ? '▾' : '▸', 'tree-toggle site-toggle');
  btn.type = 'button';
  btn.setAttribute('aria-expanded', String(entry.expanded));
  btn.setAttribute('aria-label', `${entry.expanded ? 'Collapse' : 'Expand'} site ${entry.site.name}`);
  btn.addEventListener('click', () => {
    const key = String(entry.site.id);
    if (state.collapsedSites.has(key)) state.collapsedSites.delete(key);
    else state.collapsedSites.add(key);
    renderFleet();
  });
  th.append(btn);
  th.append(statusDot(entry.health));
  th.append(node('span', String(entry.site.name), 'site-name'));
  th.append(node('span', ` · ${entry.count} device${entry.count === 1 ? '' : 's'}`, 'item-meta'));
  th.append(node('span', ` · ${entry.health.label}`, 'item-meta'));
  tr.append(th);
  return tr;
}

function renderFleet() {
  renderFleetRows();
  // A live refresh rebuilds the rows. Keep an open row menu tied to the new trigger.
  const menu = $('#row-menu');
  if (!menu || !rowMenu.key || !menu.matches(':popover-open')) return;
  const next = $$('#fleet-rows .row-menu-trigger').find((b) => b.dataset.menuKey === rowMenu.key);
  if (!next) {
    closeRowMenu();
    return;
  }
  rowMenu.trigger = next;
  next.setAttribute('aria-expanded', 'true');
  placeRowMenu();
}

function renderFleetRows() {
  const body = $('#fleet-rows');
  const siteFilter = $('#fleet-site-filter').value;
  const statusFilter = state.fleetStatus;
  const query = ($('#fleet-search').value || '').trim().toLowerCase();

  const filtered = state.devices.filter((d) => {
    if (siteFilter !== 'all' && String(d.site_id) !== siteFilter) return false;
    if (statusFilter === 'online' && !isOnlineDevice(d)) return false;
    if (statusFilter === 'not_manageable' && !isNotManageable(d)) return false;
    if (statusFilter === 'offline' && !isOffline(d)) return false;
    if (statusFilter === 'pending_pin' && !isNeedsTrust(d)) return false;
    if (query) {
      const hay = `${d.ip} ${d.vendor} ${d.model} ${d.role} ${siteNameById(d.site_id)}`.toLowerCase();
      if (!hay.includes(query)) return false;
    }
    return true;
  });

  updateFleetChips();
  body.replaceChildren();
  if (!state.devices.length) {
    fillEmpty(
      body,
      FLEET_COLS,
      'No radios added yet. Add your first tower AP or lab radio to start checking health and backing up configs.',
      'Add your first radio',
      () => openDeviceModal(),
    );
    return;
  }
  if (!filtered.length) {
    fillEmpty(body, FLEET_COLS, 'No devices match the active filter.');
    return;
  }

  const filteredIds = new Set(filtered.map((d) => String(d.id)));
  const filterActive = siteFilter !== 'all' || statusFilter !== 'all' || Boolean(query);
  const entries = [];
  const seenDevices = new Set();
  const pushDevice = (d, level) => {
    if (!d || seenDevices.has(String(d.id))) return null;
    seenDevices.add(String(d.id));
    const entry = { device: d, level, childCount: 0, expanded: true };
    entries.push(entry);
    return entry;
  };
  const sitesForRender = Array.isArray(state.topologySites) && state.topologySites.length
    ? state.topologySites
    : state.sites.map((s) => ({
      ...s,
      aps: state.devices.filter((d) => String(d.site_id) === String(s.id) && String(d.role || '').toLowerCase() === 'ap'),
      unlinked_cpes: state.devices.filter((d) => String(d.site_id) === String(s.id) && String(d.role || '').toLowerCase() !== 'ap'),
      switches: [],
      routers: [],
    }));
  for (const site of sitesForRender) {
    if (siteFilter !== 'all' && String(site.id) !== siteFilter) continue;
    const aps = (site.aps || []).filter((ap) => filteredIds.has(String(ap.id)));
    const routers = (site.routers || []).filter((d) => filteredIds.has(String(d.id)));
    const switches = (site.switches || []).filter((d) => filteredIds.has(String(d.id)));
    const unlinked = (site.unlinked_cpes || []).filter((d) => filteredIds.has(String(d.id)));
    const siteDevices = [
      ...aps.flatMap((ap) => [ap, ...(ap.cpes || [])]),
      ...routers,
      ...switches,
      ...unlinked,
    ].filter((d) => filteredIds.has(String(d.id)));
    if (!siteDevices.length) continue;
    const siteExpanded = filterActive || !state.collapsedSites.has(String(site.id));
    entries.push({
      site,
      count: siteDevices.length,
      expanded: siteExpanded,
      health: worstDeviceHealth(siteDevices),
    });
    if (!siteExpanded) {
      for (const d of siteDevices) seenDevices.add(String(d.id));
      continue;
    }
    for (const ap of aps) {
      const kids = (ap.cpes || []).filter((c) => filteredIds.has(String(c.id)));
      const apEntry = pushDevice(ap, 1);
      if (apEntry) {
        apEntry.childCount = kids.length;
        apEntry.expanded = filterActive || !state.collapsedAps.has(String(ap.id));
      }
      if (apEntry && !apEntry.expanded) {
        for (const cpe of kids) seenDevices.add(String(cpe.id));
      }
      if (apEntry && apEntry.expanded) {
        for (const cpe of kids) pushDevice(cpe, 2);
      }
    }
    for (const router of routers) pushDevice(router, 1);
    for (const sw of switches) pushDevice(sw, 1);
    for (const cpe of unlinked) pushDevice(cpe, 1);
  }
  for (const d of filtered) {
    if (!seenDevices.has(String(d.id))) pushDevice(d, 1);
  }

  for (const entry of entries) {
    if (entry.site) {
      body.append(siteHeaderRow(entry));
      continue;
    }
    const d = entry.device;
    const level = entry.level || 0;
    const status = value(d, 'measured_status', 'status').toLowerCase();
    const discovering = deviceIsDiscovering(d);
    const tr = node('tr');
    if (isOnlineDevice(d)) {
      // No row tint for a healthy radio.
    } else if (isNotManageable(d) || isNeedsTrust(d)) {
      tr.className = 'row-warning';
    } else if (discovering) {
      // Neutral while Manager completes first discovery.
    } else {
      tr.className = 'row-danger';
    }

    tr.classList.add(`level-${level}`);
    const ipCell = node('td', '', 'mono');
    if (entry.childCount) {
      const toggle = node('button', entry.expanded ? '▾' : '▸', 'tree-toggle ap-toggle');
      toggle.type = 'button';
      toggle.setAttribute('aria-expanded', String(entry.expanded));
      toggle.setAttribute('aria-label', `${entry.expanded ? 'Collapse' : 'Expand'} CPEs for ${d.ip}`);
      toggle.addEventListener('click', () => {
        const key = String(d.id);
        if (state.collapsedAps.has(key)) state.collapsedAps.delete(key);
        else state.collapsedAps.add(key);
        renderFleet();
      });
      ipCell.append(toggle);
      ipCell.append(node('span', `${entry.childCount} CPE${entry.childCount === 1 ? '' : 's'}`, 'cpe-count'));
    }
    const ip = value(d, 'ip', 'name', 'id');
    const radioUrl = httpUiUrl(d.ip);
    if (radioUrl) {
      const ipLink = node('a', ip, 'fleet-ip-link');
      ipLink.href = radioUrl;
      ipLink.target = '_blank';
      ipLink.rel = 'noopener noreferrer';
      ipCell.append(ipLink);
    } else {
      ipCell.append(node('span', ip));
    }
    const vendorCell = node('td', value(d, 'vendor'));
    const modelCell = node('td', value(d, 'model'));
    const roleCell = node('td', value(d, 'role').toUpperCase());

    const statusCell = node('td');
    const info = deviceStatusInfo(d);
    const tone = info.key === 'good' ? 'online' : info.key === 'warn' ? 'warning' : info.key === 'https-off' ? 'https-off' : info.key === 'not-manageable' ? 'not-manageable' : info.key === 'cert-changed' ? 'cert-changed' : info.key === 'offline' ? 'offline' : 'danger';
    // Healthy is the quiet default: dot + word. Problems keep a tinted pill.
    const statusPill = node('span', '', tone === 'online' ? 'status-text' : `pill ${tone}`);
    statusPill.append(statusDot(info));
    statusPill.append(document.createTextNode(info.label));
    if (info.title) {
      statusPill.title = info.title;
    }
    statusCell.append(statusPill);
    if (d.snmp_location_mismatch && d.observed_snmp_location) {
      statusCell.append(
        node(
          'span',
          `Radio says "${d.observed_snmp_location}" · Site expects "${siteNameById(d.site_id)}"`,
          'pill warning snmp-mismatch',
        ),
      );
    }

    const fwCell = node('td', value(d, 'firmware_version', 'firmware'), 'mono');
    const seenCell = node('td', formatTime(d.last_seen_at ?? d.last_seen));

    const actionCell = node('td');
    const actions = node('div', '', 'actions row-actions');
    if (d.last_error === 'https_disabled' && d.ip) {
      const httpUrl = httpUiUrl(d.ip);
      if (httpUrl) {
        const httpLink = node('a', 'Open HTTP login', 'button https-off-action small');
        httpLink.href = httpUrl;
        httpLink.target = '_blank';
        httpLink.rel = 'noopener noreferrer';
        httpLink.setAttribute('aria-label', `Open HTTP login for ${d.ip} \u2014 enable HTTPS`);
        actions.append(httpLink);
      }
    }
    if (d.id && d.pending_fingerprint && state.meRole === 'admin') {
      const approveBtn = node('button', 'Trust this radio', 'button primary small');
      approveBtn.type = 'button';
      approveBtn.addEventListener('click', () => {
        const endpoint = { ip: d.ip, pin_transport: d.pin_transport, port: d.pin_transport === 'ssh' ? 22 : 443 };
        const label = trustLabel(endpoint);
        openConfirm(
          'Trust this device?',
          `Check the ${label} against a trusted record. SHA-256 fingerprint ${d.pending_fingerprint}`,
          'Trust this device',
          async () => {
            try {
              await api(`/api/devices/${encodeURIComponent(d.id)}/pin-approval`, json({
                fingerprint: d.pending_fingerprint,
                approved_endpoint: endpoint,
              }));
              notice(`Trusted the ${label}.`);
              resetFleetRefreshTicks();
              await loadFleet();
            } catch (e) {
              notice(e.message, true);
            }
          },
        );
      });
      actions.append(approveBtn);
    }
    if (d.id && d.snmp_location_mismatch && d.observed_snmp_location && !state.isViewer) {
      const siteName = siteNameById(d.site_id);
      const useRadioBtn = node('button', "Use radio's site", 'button small');
      useRadioBtn.type = 'button';
      useRadioBtn.addEventListener('click', async () => {
        try {
          const result = await api(
            `/api/devices/${encodeURIComponent(d.id)}/sync-site-from-snmp`,
            json({}),
          );
          notice(
            `Site for ${d.ip} now follows the radio: "${value(result, 'site_name', 'observed_snmp_location')}".`,
          );
          await loadFleet();
        } catch (e) {
          notice(e.message, true);
        }
      });
      actions.append(useRadioBtn);
      const fixBtn = node('button', 'Fix SNMP location', 'button small');
      fixBtn.type = 'button';
      fixBtn.addEventListener('click', () => {
        openConfirm(
          `Fix SNMP location on ${d.ip}?`,
          `Set the SNMP location (sysLocation) on radio ${d.ip} to "${siteName}". The radio currently reports "${d.observed_snmp_location}". Manager will stage this exact change for arming. Global Stop still applies.`,
          'Review arming',
          async () => {
            try {
              const result = await api(
                `/api/devices/${encodeURIComponent(d.id)}/snmp-location/stage`,
                json({}),
              );
              $('#arm-work [name=plan_digest]').value = value(result, 'plan_digest');
              $('#arm-work [name=window_key]').value = value(result, 'window_key');
              $('#arm-summary').textContent = `Fix SNMP location: Job #${value(result, 'job_id')} sets sysLocation to "${value(result, 'target_location')}" on ${d.ip} (radio reports "${value(result, 'observed_location')}"). Verify with an arming key to allow this change.`;
              switchTab('arming');
              notice('Ready to arm the SNMP location fix.');
            } catch (e) {
              notice(e.message, true);
            }
          },
        );
      });
      actions.append(fixBtn);
    }
    const menuItems = [];
    if (d.ip) {
      const viewBtn = node('button', 'View config', 'button small');
      viewBtn.type = 'button';
      viewBtn.addEventListener('click', () => openConfigView(d.ip));
      actions.append(viewBtn);
      if (!state.isViewer) {
        menuItems.push({
          label: 'Back up config',
          run: async () => {
            try {
              const result = await api(`/api/configs/${encodeURIComponent(d.ip)}/poll`, {
                ...json({}),
                headers: { 'Idempotency-Key': crypto.randomUUID() },
              });
              notice(`Config backup started for ${d.ip} (${value(result, 'status_url', 'id')}).`);
            } catch (e) {
              notice(e.message, true);
            }
          },
        });
      }
    }
    if (d.id && !state.isViewer) {
      menuItems.push({ label: 'Edit', run: () => openEditDevice(d) });
    }
    if (d.ip) {
      menuItems.push({
        label: 'Copy IP',
        run: async () => {
          try {
            await navigator.clipboard.writeText(d.ip);
            notice(`Copied ${d.ip}.`);
          } catch {
            notice(`Copy this IP: ${d.ip}`);
          }
        },
      });
      const radioUrl = safeRadioUrl(d.ip);
      if (radioUrl) menuItems.push({ label: 'Open radio UI', href: radioUrl });
    }
    if (d.id && !state.isViewer) {
      menuItems.push({ separator: true });
      menuItems.push({
        label: 'Remove',
        danger: true,
        run: () => {
          openConfirm(
            `Remove ${d.ip}?`,
            `Remove ${d.vendor} ${d.model} (${d.ip}) from inventory. This cannot be undone.`,
            'Remove device',
            async () => {
              await api(`/api/devices/${encodeURIComponent(d.id)}`, { method: 'DELETE' });
              notice(`Removed ${d.ip} from inventory.`);
              await loadFleet();
            },
          );
        },
      });
    }
    if (menuItems.length) actions.append(rowMenuTrigger(d, menuItems));
    actionCell.append(actions);
    tr.append(ipCell, vendorCell, modelCell, roleCell, statusCell, fwCell, seenCell, actionCell);
    body.append(tr);
  }
}

async function loadFleet() {
  setInlineError('#fleet-error', '');
  try {
    const topology = await api('/api/topology');
    const sites = topology.sites || [];
    state.sites = sites;
    state.topologySites = sites;
    const devices = [];
    for (const site of sites) {
      for (const ap of site.aps || []) {
        devices.push(ap);
        for (const cpe of ap.cpes || []) devices.push(cpe);
      }
      for (const router of site.routers || []) devices.push(router);
      for (const sw of site.switches || []) devices.push(sw);
      for (const cpe of site.unlinked_cpes || []) devices.push(cpe);
    }
    state.devices = devices;
    refreshOverviewHealth();
    populateSiteSelectors();
    populateConfigTarget();
    renderRolloutDevices();

    const total = state.devices.length;
    const online = state.devices.filter((d) => isOnlineDevice(d)).length;
    const notManageable = state.devices.filter((d) => isNotManageable(d)).length;
    const offline = state.devices.filter((d) => isOffline(d)).length;
    const pendingPins = state.devices.filter((d) => isNeedsTrust(d)).length;

    $('#fleet-meta').textContent = `${state.sites.length} site(s) · ${total} device(s)`;
    setKpi('#kpi-online', total ? `${online} / ${total}` : '0', online > 0 ? 'ok' : '', total === 0);
    setKpi('#kpi-offline', String(offline), offline > 0 ? 'danger' : '', offline === 0);
    setKpi('#kpi-not-manageable', String(notManageable), notManageable > 0 ? 'warning' : '', notManageable === 0);
    setKpi('#kpi-pins', String(pendingPins), pendingPins > 0 ? 'warning' : '', pendingPins === 0);

    renderFleet();
    updateOnboarding();
    updateFreshness();
    updateFleetAutoRefresh();
  } catch (e) {
    if (e.status === 401 || e.status === 403) stopFleetRefresh();
    setInlineError('#fleet-error', `Could not load fleet inventory: ${e.message}`, loadFleet);
    $('#overview-pins').hidden = true;
    $('#overview-health strong').textContent = '—';
    $('#overview-customers strong').textContent = '—';
    $('#overview-health').classList.remove('attention');
    fillEmpty($('#fleet-rows'), 9, 'Inventory unavailable.');
  }
}

function openEditDevice(d) {
  state.editingDeviceId = d.id;
  const form = $('#edit-device-form');
  form.reset();
  $('#edit-device-dialog-error').textContent = '';
  const ipInput = form.querySelector('[name=ip]');
  if (ipInput) ipInput.value = d.ip || '';
  const editingDevice = d;
  const siteSel = $('#edit-site');
  siteSel.replaceChildren();
  for (const s of state.sites) {
    const opt = node('option', s.name);
    opt.value = String(s.id);
    siteSel.append(opt);
  }
  siteSel.value = d.site_id == null ? '' : String(d.site_id);
  const roleSel = $('#edit-role');
  if (roleSel) roleSel.value = String(d.role || 'ap').toLowerCase();
  const parentSel = $('#edit-parent');
  parentSel.replaceChildren(node('option', 'None (no parent AP)'));
  parentSel.firstChild.value = '';
  for (const other of state.devices) {
    if (!other.id || !(String(other.role || '').toLowerCase() === 'ap' && other.id !== editingDevice.id)) continue;
    const opt = node('option', `${other.ip} · ${value(other, 'role').toUpperCase()}`);
    opt.value = String(other.id);
    parentSel.append(opt);
  }
  parentSel.value = d.parent_device_id == null ? '' : String(d.parent_device_id);
  $('#edit-device-dialog').showModal();
}

function trustLabel(endpoint) {
  const kind = endpoint.pin_transport === 'ssh' ? 'SSH host key' : 'TLS certificate';
  const host = endpoint.ip.includes(':') ? `[${endpoint.ip}]` : endpoint.ip;
  return `${kind} for ${host}:${endpoint.port}`;
}

function resetDeviceTrustPanel() {
  $('#device-form button[type=submit]').hidden = false;
  state.pendingProbe = null;
  $('#device-trust-panel').hidden = true;
  $('#device-probe-status').textContent = '';
  $('#device-trust-row').hidden = true;
  $('#device-trust-fingerprint').textContent = '';
  $('#device-trust-connect').hidden = true;
  $('#device-trust-anyway').hidden = true;
  const banner = $('#device-https-disabled');
  if (banner) banner.hidden = true;
}

function showHttpsDisabledBanner(ip) {
  const banner = $('#device-https-disabled');
  const link = $('#device-http-login');
  if (!banner || !link) return;
  const url = httpUiUrl(ip);
  link.hidden = !url;
  if (url) link.href = url;
  banner.hidden = false;
}

function openDeviceModal() {
  $('#device-dialog-error').textContent = '';
  $('#device-form').reset();
  resetDeviceTrustPanel();
  $('#device-dialog').showModal();
}

async function submitDevice(payload, trusted) {
  const created = await api('/api/devices', json(payload));
  $('#device-dialog').close();
  resetFleetRefreshTicks();
  await loadFleet();
  if (trusted) {
    notice(`Added & trusted ${created.ip} — discovering radio details and site…`);
  } else {
    notice(`Added ${created.ip}. Click "Trust this radio" when Manager shows its fingerprint.`);
  }
}

const TERMINAL_ROLLOUT = new Set(['complete', 'cancelled']);
const VENDOR_LABEL = { tachyon: 'Tachyon', ubiquiti: 'Ubiquiti', cambium: 'Cambium', mikrotik: 'MikroTik' };

function vendorLabel(vendor) {
  return VENDOR_LABEL[vendor] || String(vendor || '');
}

// Scheduled window keys end in "@<IANA zone>".
function windowZone(windowKey) {
  const m = /@([A-Za-z0-9_+\-/]+)$/.exec(String(windowKey || ''));
  return m ? m[1] : undefined;
}

// Format a window in the schedule's own time zone, for example
// "Tue, Dec 15 · 03:00–04:00 CST". An unknown zone falls back to local time.
function formatWindow(startMs, endMs, cutoffMs, timeZone) {
  const fmt = (opts) => {
    try {
      return new Intl.DateTimeFormat('en-US', { timeZone, ...opts });
    } catch {
      return new Intl.DateTimeFormat('en-US', opts);
    }
  };
  const start = new Date(startMs);
  const day = fmt({ weekday: 'short', month: 'short', day: 'numeric' }).format(start);
  const hm = fmt({ hour: '2-digit', minute: '2-digit', hourCycle: 'h23' });
  const zonePart = fmt({ timeZoneName: 'short' }).formatToParts(start).find((p) => p.type === 'timeZoneName');
  const zone = zonePart ? ` ${zonePart.value}` : '';
  const range = endMs ? `${hm.format(start)}–${hm.format(new Date(endMs))}` : hm.format(start);
  return {
    range: `${day} · ${range}${zone}`,
    cutoff: cutoffMs ? `${hm.format(new Date(cutoffMs))}${zone}` : '',
  };
}

async function getArmingAssertion(challenge) {
  const allowCredentials = (challenge.allow_credentials || []).map((id) => ({
    type: 'public-key',
    id: decode64(id),
  }));
  if (!allowCredentials.length) throw Error('Register an eligible key on the Arming tab first.');
  if (!navigator.credentials) throw Error('This browser does not support WebAuthn.');
  const assertion = await navigator.credentials.get({
    publicKey: {
      challenge: decode64(challenge.challenge),
      rpId: location.hostname,
      allowCredentials,
      userVerification: 'required',
      timeout: 60000,
    },
  });
  return {
    challenge_id: challenge.id,
    credential_id: bytesToBase64(new Uint8Array(assertion.rawId)),
    client_data_json: bytesToBase64(new Uint8Array(assertion.response.clientDataJSON)),
    authenticator_data: bytesToBase64(new Uint8Array(assertion.response.authenticatorData)),
    signature: bytesToBase64(new Uint8Array(assertion.response.signature)),
  };
}

async function proveKeyChange(operation) {
  const challenge = await api('/api/arming/keys/assertion-challenge', json(operation));
  return getArmingAssertion(challenge);
}

async function armPlan(planDigest, windowKey) {
  const challenge = await api('/api/arming/challenges', json({
    plan_digest: String(planDigest || '').trim(),
    window_key: String(windowKey || '').trim(),
  }));
  const result = await api('/api/arming/verify', json(await getArmingAssertion(challenge)));
  loadAudit();
  return result;
}

function setHeroArm(label, enabled) {
  const btn = $('#hero-arm');
  if (!btn) return;
  btn.textContent = label;
  btn.disabled = !enabled;
}

function setPill(el, text, tone) {
  if (!el) return;
  el.textContent = text;
  el.className = `pill ${tone}`;
}

async function loadPlanPreview() {
  const windowEl = $('#hero-window');
  const groupsEl = $('#hero-groups');
  if (!windowEl || !groupsEl) return;
  if (state.meRole === null) await loadIdentity();
  if (state.meRole !== 'admin') {
    state.planPreview = null;
    windowEl.textContent = 'Only admins can see and arm the automatic rollout.';
    groupsEl.replaceChildren();
    setPill($('#hero-armed'), 'Admin only', 'unknown');
    setHeroArm(state.requireHardwareKey ? 'Touch YubiKey to arm' : 'Verify to arm', false);
    return;
  }
  windowEl.textContent = 'Loading the next maintenance window…';
  setHeroArm(state.requireHardwareKey ? 'Touch YubiKey to arm' : 'Verify to arm', false);
  try {
    const preview = await api('/api/firmware/plan-preview');
    // A stale plan can come back with no digest. Treat it as no rollout, so arming never signs an empty plan.
    const rollout = preview.rollout && /^[0-9a-f]{64}$/.test(String(preview.rollout.plan_digest || '')) ? preview.rollout : null;
    state.planPreview = { ...preview, rollout };
    const win = preview.window || {};
    const groups = Array.isArray(preview.groups) ? preview.groups : [];
    if (!win.enabled) {
      windowEl.textContent = 'No maintenance schedule is set. Set one on the Settings tab.';
    } else {
      const w = formatWindow(win.start_utc_ms, win.window_end_utc_ms, win.cutoff_utc_ms, win.timezone);
      windowEl.textContent = w.cutoff ? `${w.range} · no new updates after ${w.cutoff}` : w.range;
    }
    groupsEl.replaceChildren();
    if (!groups.length) {
      groupsEl.append(node('p', win.enabled ? 'All radios run their target firmware. Nothing to update.' : 'Set a schedule to plan a rollout.', 'subcopy'));
    }
    let ready = 0;
    for (const g of groups) {
      const row = node('div', '', 'item hero-group');
      const main = node('div', '', 'item-main');
      main.append(node('strong', `${vendorLabel(g.vendor)} ${g.model || g.family || ''} · ${String(g.kind || '').toUpperCase()}`.trim()));
      const count = Number(g.device_count) || 0;
      main.append(node('span', `${count} radio${count === 1 ? '' : 's'} · ${g.running_version || '—'} → ${g.target_version || '—'}`, 'item-meta'));
      row.append(main);
      const pills = node('span', '', 'actions wrap');
      if (g.canary) pills.append(node('span', 'Canary', 'pill info'));
      if (g.blocked_reason) pills.append(node('span', g.blocked_reason, 'pill warning'));
      else ready += count;
      row.append(pills);
      groupsEl.append(row);
    }
    if (rollout && rollout.armed) {
      setPill($('#hero-armed'), 'Armed', 'safe');
      setHeroArm('Armed for this window', false);
    } else {
      setPill($('#hero-armed'), rollout ? 'Plan ready · not armed' : 'Not armed', rollout ? 'warning' : 'unknown');
      setHeroArm(state.requireHardwareKey ? 'Touch YubiKey to arm' : 'Verify to arm', Boolean(win.enabled && (rollout || ready)));
    }
  } catch (e) {
    state.planPreview = null;
    setPill($('#hero-armed'), 'Unknown', 'unknown');
    windowEl.textContent = '';
    groupsEl.replaceChildren();
    const box = node('div', '', 'inline-alert danger');
    box.append(node('span', `Could not load the rollout plan: ${e.message}`));
    const retry = node('button', 'Retry', 'button small');
    retry.type = 'button';
    retry.addEventListener('click', loadPlanPreview);
    box.append(retry);
    groupsEl.append(box);
  }
}

async function heroArm(ev) {
  const btn = ev.currentTarget;
  btn.disabled = true;
  setStatus('#hero-status', '');
  try {
    let rollout = state.planPreview && state.planPreview.rollout;
    if (!rollout) {
      setStatus('#hero-status', 'Creating the scheduled plan…');
      rollout = await api('/api/firmware/rollouts/auto', json({}));
    }
    setStatus('#hero-status', 'Follow the browser instructions to arm the plan.');
    const grant = await armPlan(rollout.plan_digest, rollout.window_key);
    setStatus('#hero-status', `Armed Rollout #${value(rollout, 'id')}. The grant expires ${formatTime(grant.expires_at)}.`);
    notice(`Armed Rollout #${value(rollout, 'id')}.`);
  } catch (e) {
    setStatus('#hero-status', e.message, true);
    notice(e.message, true);
  } finally {
    await Promise.all([loadPlanPreview(), loadRollouts()]);
  }
}

function targetCard(fam) {
  const card = node('div', '', 'target-card');
  const head = node('div', '', 'item-main');
  head.append(node('strong', fam.label || `${vendorLabel(fam.vendor)} ${fam.family}`));
  const models = Array.isArray(fam.models) ? fam.models.join(', ') : '';
  const latest = fam.latest_stable && fam.latest_stable.version;
  head.append(node('span', [models, latest ? `Latest stable ${latest}` : 'No stable release yet'].filter(Boolean).join(' · '), 'item-meta'));
  card.append(head);
  const releases = Array.isArray(fam.releases) ? fam.releases : [];
  const label = node('label', 'Target version');
  const select = node('select');
  const follow = node('option', latest ? `Latest stable (${latest})` : 'Latest stable');
  follow.value = '';
  select.append(follow);
  for (const r of releases) {
    const opt = node('option', `${r.version}${r.channel && r.channel !== 'stable' ? ` (${r.channel})` : ''}${r.downloaded === false ? ' · not downloaded' : ''}`);
    opt.value = r.version;
    opt.disabled = r.downloaded === false;
    select.append(opt);
  }
  const target = fam.target || {};
  const current = target.pinned ? String(target.version || '') : '';
  select.value = current;
  label.append(select);
  card.append(label);
  select.addEventListener('change', async () => {
    const chosen = select.value || null;
    select.value = current;
    const send = async (allowDowngrade) => {
      await api('/api/firmware/targets', json({
        vendor: fam.vendor,
        family: fam.family,
        version: chosen,
        allow_downgrade: allowDowngrade,
      }));
      setStatus('#targets-status', `${fam.label || fam.family} now targets ${chosen || 'the latest stable release'}.`);
      await Promise.all([loadReleases(), loadPlanPreview()]);
    };
    try {
      await send(false);
    } catch (e) {
      if (e.code === 'downgrade_requires_confirmation') {
        openConfirm(
          `Downgrade ${fam.label || fam.family} to ${chosen}?`,
          `${chosen} is older than the firmware on some radios. Manager installs it in the next window. Downgrades can remove features or reset settings.`,
          'Downgrade',
          async () => {
            try {
              await send(true);
            } catch (err) {
              setStatus('#targets-status', err.message, true);
            }
          },
        );
        return;
      }
      setStatus('#targets-status', e.message, true);
    }
  });
  return card;
}

async function loadReleases() {
  const box = $('#firmware-targets');
  if (!box) return;
  if (state.meRole === null) await loadIdentity();
  const fetchBtn = $('#firmware-fetch');
  if (fetchBtn) fetchBtn.hidden = state.meRole !== 'admin';
  if (state.meRole !== 'admin') {
    box.replaceChildren(node('p', 'Only admins can change firmware targets.', 'subcopy'));
    return;
  }
  box.replaceChildren(node('p', 'Loading firmware releases…', 'subcopy'));
  try {
    const result = await api('/api/firmware/releases');
    const families = Array.isArray(result.families) ? result.families : [];
    $('#targets-checked').textContent = result.last_checked_at
      ? `Last checked ${formatTime(result.last_checked_at)}.`
      : 'Manager has not checked for vendor firmware yet.';
    box.replaceChildren();
    if (!families.length) {
      box.append(node('p', 'No firmware families yet. Click Check for updates.', 'subcopy'));
      return;
    }
    for (const fam of families) box.append(targetCard(fam));
  } catch (e) {
    box.replaceChildren();
    const alertBox = node('div', '', 'inline-alert danger');
    alertBox.append(node('span', `Could not load firmware releases: ${e.message}`));
    const retry = node('button', 'Retry', 'button small');
    retry.type = 'button';
    retry.addEventListener('click', loadReleases);
    alertBox.append(retry);
    box.append(alertBox);
  }
}

async function fetchFirmware(ev) {
  const btn = ev.currentTarget;
  btn.disabled = true;
  setStatus('#targets-status', 'Checking vendor sites…');
  try {
    const result = await api('/api/firmware/fetch', json({}));
    const n = Number(result.new_releases) || 0;
    setStatus('#targets-status', n ? `Found ${n} new release${n === 1 ? '' : 's'}.` : 'No new releases.');
    await Promise.all([loadReleases(), loadPlanPreview()]);
  } catch (e) {
    setStatus('#targets-status', e.message, true);
    // A failed source can still leave new releases in other families.
    await Promise.all([loadReleases(), loadPlanPreview()]);
  } finally {
    btn.disabled = false;
  }
}

function syncRolloutScheduleMode() {
  const form = $('#rollout-create');
  const manual = form.elements.schedule_mode.value === 'manual';
  $('#rollout-manual-fields').hidden = !manual;
  for (const name of ['window_key', 'cutoff_minutes']) {
    form.elements[name].disabled = !manual;
    form.elements[name].required = manual;
  }
}

async function loadNextFirmwareWindow() {
  if (state.meRole === null) await loadIdentity();
  const summary = $('#rollout-next-window-summary');
  const retry = $('#rollout-window-retry');
  retry.hidden = true;
  if (state.meRole !== 'admin') {
    summary.textContent = 'Only admins can schedule firmware rollouts.';
    return;
  }
  summary.textContent = 'Checking the maintenance schedule…';
  try {
    const win = await api('/api/firmware/next-window');
    const mode = $('#rollout-schedule-mode');
    if (!mode.dataset.touched) {
      mode.value = win.enabled ? 'scheduled' : 'manual';
      syncRolloutScheduleMode();
    }
    if (!win.enabled) {
      summary.textContent = 'Enable the maintenance schedule in Settings, or choose Manual window.';
      return;
    }
    const w = formatWindow(win.start_utc_ms, win.window_end_utc_ms, win.cutoff_utc_ms, win.timezone);
    summary.textContent = `Next window: ${w.range} · no new updates after ${w.cutoff}`;
  } catch (e) {
    summary.textContent = `Could not load maintenance window: ${e.message}`;
    retry.hidden = false;
  }
}

function loadFirmwareTab() {
  loadPlanPreview();
  loadNextFirmwareWindow();
  loadReleases();
  loadRollouts();
  loadFirmwareCatalog();
}

async function loadRollouts() {
  const box = $('#rollout-list');
  if (!box) return;
  try {
    const result = await api('/api/firmware/rollouts');
    const rollouts = result.rollouts || [];
    box.replaceChildren();
    if (!rollouts.length) {
      box.append(node('p', 'No firmware rollouts yet.', 'subcopy'));
      return;
    }
    for (const rollout of rollouts) box.append(rolloutCard(rollout));
  } catch (e) {
    box.replaceChildren();
    const alertBox = node('div', '', 'inline-alert danger');
    alertBox.append(node('span', `Could not load rollouts: ${e.message}`));
    const retry = node('button', 'Retry', 'button small');
    retry.type = 'button';
    retry.addEventListener('click', loadRollouts);
    alertBox.append(retry);
    box.append(alertBox);
  }
}

function formatBytes(size) {
  const n = Number(size);
  if (!Number.isFinite(n) || n < 0) return '—';
  if (n < 1024) return `${n} B`;
  const units = ['KB', 'MB', 'GB'];
  let valueBytes = n / 1024;
  let unit = units[0];
  for (let i = 1; i < units.length && valueBytes >= 1024; i += 1) {
    valueBytes /= 1024;
    unit = units[i];
  }
  return `${valueBytes.toFixed(1)} ${unit}`;
}

function focusField(selector) {
  const el = $(selector);
  if (!el) return;
  el.scrollIntoView({ block: 'center' });
  el.focus({ preventScroll: true });
}

async function loadFirmwareCatalog() {
  const box = $('#firmware-catalog-list');
  if (!box) return;
  if (state.meRole === null) await loadIdentity();
  try {
    const result = await api('/api/firmware/artifacts');
    const artifacts = result.artifacts || [];
    box.replaceChildren();
    if (!artifacts.length) {
      box.append(node('p', 'No firmware uploaded yet.', 'subcopy'));
      return;
    }
    for (const artifact of artifacts) {
      const sha256 = String(artifact.sha256 || '');
      const approvals = Array.isArray(artifact.approvals) ? artifact.approvals : [];
      const row = node('article', '', 'item firmware-catalog-item');
      const main = node('div', '', 'item-main');
      main.append(node('strong', String(artifact.filename || 'firmware')));
      const shortSha = node('code', sha256 ? `${sha256.slice(0, 12)}…` : '—', 'mono');
      if (sha256) shortSha.title = sha256;
      const meta = node('span', '', 'item-meta');
      meta.append(shortSha);
      meta.append(document.createTextNode(` · ${formatBytes(artifact.size_bytes)} · Uploaded ${formatTime(artifact.uploaded_at)}`));
      if (artifact.uploaded_by) meta.append(document.createTextNode(` by ${artifact.uploaded_by}`));
      main.append(meta);
      const pills = node('span', '', 'actions wrap');
      if (approvals.length) {
        for (const approval of approvals) {
          pills.append(node('span', `Approved: ${approval.vendor} ${approval.model} → ${approval.target_version}`, 'pill safe'));
        }
      } else {
        pills.append(node('span', 'Not yet approved', 'pill unknown'));
      }
      main.append(pills);
      row.append(main);

      const actions = node('div', '', 'actions wrap');
      // Approve and rollout-create endpoints are admin-only, so only
      // offer the picker buttons to admins.
      if (sha256 && state.meRole === 'admin') {
        const useBtn = node('button', 'Use in approval', 'button small');
        useBtn.type = 'button';
        useBtn.setAttribute('aria-label', `Use in approval: ${artifact.filename || 'firmware'}`);
        useBtn.addEventListener('click', () => {
          const first = approvals[0];
          $('#firmware-approve [name=sha256]').value = sha256;
          if (first) {
            const vendor = $('#firmware-approve [name=vendor]');
            if (vendor && [...vendor.options].some((o) => o.value === first.vendor)) vendor.value = first.vendor;
            $('#firmware-approve [name=model]').value = first.model || '';
            $('#firmware-approve [name=running_version]').value = first.running_version || '';
            $('#firmware-approve [name=target_version]').value = first.target_version || '';
          }
          focusField('#firmware-approve [name=sha256]');
        });
        actions.append(useBtn);
        if (approvals.length) {
          const selectBtn = node('button', 'Select for rollout', 'button primary small');
          selectBtn.type = 'button';
          selectBtn.setAttribute('aria-label', `Select for rollout: ${artifact.filename || 'firmware'}`);
          selectBtn.addEventListener('click', () => {
            $('#rollout-create [name=sha256]').value = sha256;
            focusField('#rollout-create [name=sha256]');
          });
          actions.append(selectBtn);
        }
      }
      if (sha256) {
        const copyBtn = node('button', 'Copy SHA-256', 'button small');
        copyBtn.type = 'button';
        copyBtn.setAttribute('aria-label', `Copy SHA-256 for ${artifact.filename || 'firmware'}`);
        copyBtn.addEventListener('click', async () => {
          try {
            await navigator.clipboard.writeText(sha256);
            notice('SHA-256 copied.');
          } catch {
            notice(sha256);
          }
        });
        actions.append(copyBtn);
      }
      if (actions.children.length) row.append(actions);
      box.append(row);
    }
  } catch (e) {
    box.replaceChildren(node('p', `Could not load uploaded firmware: ${e.message}`, 'notice-error'));
  }
}

const ROLLOUT_TONE = { queued: 'info', running: 'info', held: 'warning', complete: 'safe', cancelled: 'unknown' };

function rolloutCard(rollout) {
  const id = value(rollout, 'id', 'rollout_id');
  const status = String(rollout.status || '');
  const card = node('article', '', 'item rollout-card');
  const main = node('div', '', 'item-main');
  const title = node('span', '', 'actions wrap');
  title.append(node('strong', `Rollout #${id}`));
  title.append(node('span', status ? status[0].toUpperCase() + status.slice(1) : 'Unknown', `pill ${ROLLOUT_TONE[status] || 'unknown'}`));
  if (rollout.scheduled) title.append(node('span', 'Scheduled', 'pill info'));
  main.append(title);
  let when = `Window ${value(rollout, 'window_key')}`;
  if (rollout.start_utc_ms) {
    const w = formatWindow(rollout.start_utc_ms, null, rollout.cutoff_utc_ms, windowZone(rollout.window_key));
    when = w.cutoff ? `Starts ${w.range} · no new updates after ${w.cutoff}` : `Starts ${w.range}`;
  }
  main.append(node('span', `${when} · Created ${formatTime(rollout.created_at)}`, 'item-meta'));
  if (rollout.held_reason) main.append(node('span', `Held: ${rollout.held_reason}`, 'notice-error'));
  const detail = node('div', '', 'stack');
  detail.hidden = true;
  main.append(detail);
  const result = node('div', '');
  result.setAttribute('role', 'status');
  main.append(result);
  card.append(main);

  const actions = node('div', '', 'actions wrap');
  const addButton = (label, cls, fn) => {
    const btn = node('button', label, cls);
    btn.type = 'button';
    btn.setAttribute('aria-label', `${label} Rollout #${id}`);
    btn.addEventListener('click', async (ev) => {
      const el = ev.currentTarget;
      el.disabled = true;
      try {
        await fn();
      } catch (e) {
        result.textContent = e.message;
        result.className = 'notice-error';
      } finally {
        el.disabled = false;
      }
    });
    actions.append(btn);
  };
  const active = !TERMINAL_ROLLOUT.has(status);
  if (active && state.meRole === 'admin') {
    addButton('Arm', 'button small', async () => {
      result.textContent = 'Follow the browser instructions to arm the plan.';
      result.className = 'notice-ok';
      const grant = await armPlan(rollout.plan_digest, rollout.window_key);
      result.textContent = `Armed. The grant expires ${formatTime(grant.expires_at)}.`;
      notice(`Armed Rollout #${id}.`);
      loadPlanPreview();
    });
  }
  addButton('Inspect', 'button small', async () => {
    if (!detail.hidden) {
      detail.hidden = true;
      return;
    }
    const full = await api(`/api/firmware/rollouts/${encodeURIComponent(id)}`);
    const members = Array.isArray(full.members) ? full.members : [];
    detail.replaceChildren(node('code', `Plan ${value(full, 'plan_digest')}`, 'mono item-meta'));
    if (!members.length) detail.append(node('span', 'No radios in this rollout.', 'item-meta'));
    for (const m of members) {
      const dev = state.devices.find((d) => String(d.id) === String(m.device_id));
      const name = dev ? (dev.name || dev.ip) : `Radio #${m.device_id}`;
      detail.append(node('span', `${m.position}. ${name} · ${String(m.kind || '').toUpperCase()} · ${m.status}`, 'item-meta'));
    }
    detail.hidden = false;
  });
  if (state.meRole === 'admin' && !rollout.scheduled && (status === 'queued' || status === 'running')) {
    addButton('Step', 'button small', async () => {
      await api(`/api/firmware/rollouts/${encodeURIComponent(id)}/step`, json({}));
      notice(`Rollout #${id} step accepted.`);
      await loadRollouts();
    });
  }
  if (state.meRole === 'admin' && status === 'held') {
    // One key per card render. A repeated click resends the same key, and the server treats it as a no-op.
    const resumeKey = `rollout-${id}-${crypto.randomUUID()}`;
    addButton('Resume', 'button small', async () => {
      await api(`/api/firmware/rollouts/${encodeURIComponent(id)}/resume`, json({ resume_key: resumeKey }));
      notice(`Rollout #${id} resumed.`);
      await loadRollouts();
    });
  }
  if (active && state.meRole === 'admin') {
    addButton('Cancel', 'button small quiet-danger', async () => {
      openConfirm(
        `Cancel Rollout #${id}?`,
        'Cancelling stops all remaining radios in this rollout permanently. Radios that already updated keep their firmware.',
        'Cancel rollout',
        async () => {
          try {
            await api(`/api/firmware/rollouts/${encodeURIComponent(id)}/cancel`, json({}));
            notice(`Rollout #${id} cancelled.`);
            await Promise.all([loadRollouts(), loadPlanPreview()]);
          } catch (e) {
            notice(e.message, true);
          }
        },
      );
    });
  }
  card.append(actions);
  return card;
}

async function loadKeys() {
  const box = $('#key-list');
  if (state.meRole !== 'admin') {
    box.replaceChildren(node('p', 'Only administrators can manage arming keys.', 'subcopy'));
    return;
  }
  try {
    const result = await api('/api/arming/keys');
    const keys = Array.isArray(result) ? result : (result.keys || []);
    const activeKeys = keys.filter((key) => !key.revoked_at);
    state.activeKeyCount = activeKeys.length;
    state.usableKeyCount = activeKeys.filter((key) => key.hardware_attested || !state.requireHardwareKey).length;
    const ready = state.usableKeyCount;
    setKpi('#kpi-keys', String(ready), ready === 0 ? 'warning' : 'ok', ready === 0);
    updateOnboarding();

    box.replaceChildren();
    if (!keys.length) {
      box.append(node('p', 'Register an arming key to arm fleet writes.', 'subcopy'));
      return;
    }
    for (const key of keys) {
      const row = node('div', '', 'item');
      const main = node('div', '', 'item-main');
      main.append(node('strong', `${value(key, 'label')} (#${value(key, 'id')})`));
      const keyType = key.hardware_attested ? 'Hardware key' : 'Passkey';
      const status = key.revoked_at
        ? `Revoked ${formatTime(key.revoked_at)}`
        : `Registered ${formatTime(key.registered_at)}`;
      main.append(node('span', `${keyType} · ${status}`, 'item-meta'));
      row.append(main);
      if (key.revoked_at) {
        row.append(node('span', 'Revoked', 'pill danger'));
      } else {
        if (!key.hardware_attested && state.requireHardwareKey) {
          row.append(node('span', 'Blocked by hardware key policy', 'pill warning'));
        }
        const revokeBtn = node('button', 'Revoke', 'button small');
        revokeBtn.type = 'button';
        revokeBtn.disabled = activeKeys.length <= 1;
        revokeBtn.addEventListener('click', () => {
          openConfirm(
            `Revoke ${keyType.toLowerCase()} "${key.label}"?`,
            'Verify with an existing arming key. Revoking this key also revokes its grants.',
            'Revoke key',
            async () => {
              const assertion = await proveKeyChange({ operation: 'revoke', key_id: key.id });
              await api(`/api/arming/keys/${encodeURIComponent(key.id)}`, { method: 'DELETE', body: JSON.stringify(assertion) });
              await loadKeys();
              setStatus('#key-result', `Revoked key "${key.label}".`);
              notice(`${keyType} "${key.label}" revoked.`);
            },
          );
        });
        row.append(revokeBtn);
      }
      box.append(row);
    }
  } catch (e) {
    box.replaceChildren(node('p', `Could not load keys: ${e.message}`, 'notice-error'));
  }
}

async function loadStandards() {
  const box = $('#standards-list');
  const scope = $('#standards-scope') ? $('#standards-scope').value : 'global:all';
  const path = scope === 'global:all'
    ? '/api/standards?scope=global:all'
    : `/api/standards?scope=${encodeURIComponent(scope)}`;
  try {
    const result = await api(path);
    const data = Array.isArray(result) ? result : (result.assignments || result.standards || []);
    box.replaceChildren();
    if (!data.length) {
      box.append(node('p', 'No scoped standards are configured for this scope.', 'subcopy'));
      return;
    }
    for (const item of data) {
      const row = node('div', '', 'item');
      const main = node('div', '', 'item-main');
      main.append(node('strong', value(item, 'key', 'name')));
      main.append(node('span', `${value(item, 'scope', 'scope_level')} · ${display(item.value)}`, 'item-meta'));
      row.append(main);
      box.append(row);
    }
  } catch (e) {
    box.replaceChildren(node('p', `Could not load standards: ${e.message}`, 'notice-error'));
  }
}

async function loadDrift() {
  const body = $('#drift-rows');
  const summary = $('#drift-summary');
  const status = $('#drift-filter').value;
  setInlineError('#drift-error', '');
  fillEmpty(body, 7, 'Loading compliance…');
  try {
    const query = new URLSearchParams({ limit: '200' });
    if (status !== 'all') query.set('status', status);
    const result = await api(`/api/standards/drift?${query}`);
    const counts = result.summary || {};
    const driftCount = Number(counts.drift || 0);
    $('#overview-drift strong').textContent = driftCount.toLocaleString();
    $('#overview-drift').classList.toggle('attention', driftCount > 0);
    setKpi('#kpi-drift', String(driftCount), driftCount > 0 ? 'danger' : 'ok', driftCount === 0);

    summary.replaceChildren();
    for (const [key, label] of [['compliant', '● Compliant'], ['drift', '■ Drift'], ['unknown', '▲ Unknown']]) {
      summary.append(node('span', `${label}: ${value(counts, key)}`, `pill ${key}`));
    }

    body.replaceChildren();
    const items = result.items || [];
    if (!items.length) {
      fillEmpty(body, 7, 'No matching managed fields.');
      return;
    }
    for (const item of items) {
      const tr = node('tr');
      if (item.status === 'drift') tr.className = 'row-danger';
      else if (item.status === 'unknown') tr.className = 'row-warning';
      const cells = [
        value(item, 'ip'),
        value(item, 'vendor'),
        value(item, 'field'),
        display(item.expected),
        display(item.observed),
        value(item, 'status'),
        value(item, 'source'),
      ];
      cells.forEach((cellVal, idx) => {
        const td = node('td');
        if (idx === 0) {
          td.className = 'mono';
          td.textContent = cellVal;
        } else if (idx === 5) {
          const cue = cellVal === 'compliant' ? '● ' : cellVal === 'drift' ? '■ ' : '▲ ';
          td.append(node('span', `${cue}${cellVal}`, `pill ${cellVal}`));
        } else {
          td.textContent = cellVal;
        }
        tr.append(td);
      });
      body.append(tr);
    }
  } catch (e) {
    $('#overview-drift strong').textContent = '—';
    $('#overview-drift').classList.remove('attention');
    summary.textContent = 'Compliance status unavailable';
    setInlineError('#drift-error', `Could not load fleet compliance: ${e.message}`, loadDrift);
    fillEmpty(body, 7, 'Compliance could not be loaded.');
  }
}

async function loadAudit() {
  const body = $('#audit-rows');
  try {
    const verification = await api('/api/audit/verify');
    const status = $('#audit-verification');
    status.classList.toggle('audit-verification-alert', verification.verified === false);
    status.textContent = verification.verified
      ? `Manager writes verified. Off-box audit syslog ${verification.syslog_configured ? 'is configured' : 'is not configured'}. ${verification.legacy_unproven_grants} legacy grants have no stored proof.`
      : `EMERGENCY: Manager write verification failed. ${verification.invalid_grants.length} invalid grants; ${verification.unsigned_manager_writes.length} unsigned Manager writes. Off-box syslog ${verification.syslog_configured ? 'is configured' : 'is not configured'}.`;
    const result = await api('/api/audit');
    const events = Array.isArray(result) ? result : (result.items || result.events || result.audit || []);
    body.replaceChildren();
    if (!events.length) {
      fillEmpty(body, 4, 'No recent audit events.');
      return;
    }
    for (const event of events.slice(0, 40)) {
      const tr = node('tr');
      const resVal = value(event, 'result', 'outcome');
      tr.append(node('td', formatTime(event.timestamp ?? event.created_at ?? event.at), 'mono'));
      tr.append(node('td', value(event, 'actor')));
      tr.append(node('td', value(event, 'action'), 'mono'));
      const resTd = node('td');
      const tone = resVal === 'accepted' || resVal === 'cleared' ? 'online' : resVal === 'refused' ? 'danger' : 'info';
      resTd.append(node('span', resVal, `pill ${tone}`));
      tr.append(resTd);
      body.append(tr);
    }
  } catch (e) {
    fillEmpty(body, 4, `Audit unavailable: ${e.message}`);
  }
}

const SETTINGS_BOOL_FIELDS = [
  'schedule_enabled', 'allow_downgrade', 'weather_check_enabled',
  'firmware_beta_enabled', 'autoupdate_enabled',
];
const SETTINGS_TEXT_FIELDS = [
  'schedule_days', 'timezone', 'schedule_scope_data', 'zip_code',
  'min_temperature_c', 'firmware_canary_hold_days', 'firmware_update_cooldown_days',
  'firmware_window_ramp_minutes', 'poller_concurrency',
  'schedule_start_hour', 'schedule_end_hour',
];
const SETTINGS_SELECT_FIELDS = ['schedule_scope', 'bank_mode', 'temperature_unit'];

function settingsField(form, name) {
  return form ? form.querySelector(`[name="${name}"]`) : null;
}

function applySettingsGating() {
  const admin = state.meRole === 'admin';
  const form = $('#settings-form');
  if (form) {
    for (const el of form.querySelectorAll('input, select, textarea')) el.disabled = !admin;
  }
  const save = $('#settings-save');
  if (save) save.hidden = !admin;
  $('#require-hardware-key').disabled = !admin || !state.armingPolicyLoaded || state.savingArmingPolicy;
  const card = $('#users-card');
  if (card) card.hidden = !admin;
}

function applySettingsValues(values) {
  state.settingsLoaded = { ...values };
  state.armingPolicyLoaded = true;
  applyArmingPolicy(values['arming.require_hardware_key'] !== 'false');
  const form = $('#settings-form');
  if (!form) return;
  const clearSlack = settingsField(form, 'clear_slack_webhook');
  if (clearSlack) clearSlack.checked = false;
  for (const name of SETTINGS_BOOL_FIELDS) {
    const el = settingsField(form, name);
    if (el) el.checked = values[name] === 'true' || values[name] === true;
  }
  for (const name of [...SETTINGS_TEXT_FIELDS, ...SETTINGS_SELECT_FIELDS]) {
    const el = settingsField(form, name);
    if (el && values[name] !== undefined && values[name] !== null) el.value = String(values[name]);
  }
  const slack = settingsField(form, 'slack_webhook_url');
  if (slack) slack.value = values.slack_webhook_url || '';
}

function applyArmingPolicy(required) {
  state.requireHardwareKey = required;
  $('#require-hardware-key').checked = required;
  const tab = $('#tab-arming');
  tab.setAttribute('aria-label', required ? 'Hardware YubiKey Arming' : 'Arming');
  tab.title = required ? 'YubiKey' : 'Arming';
  const suffix = $('#arm-tab-suffix');
  $('#arm-tab-prefix').textContent = required ? 'Hardware ' : '';
  suffix.previousSibling.textContent = tab.title;
  suffix.textContent = required ? ' Arming' : '';
  $('#step-key-title').textContent = required ? '2. Register a YubiKey' : '2. Register an arming key';
  $('#key-register-help').textContent = required
    ? 'Plug in your YubiKey and follow the browser instructions.'
    : 'Use a YubiKey or save a passkey with your device or passkey provider.';
  $('#key-register button').textContent = required ? 'Register YubiKey' : 'Register an arming key';
  $('#arm-work-help').textContent = required
    ? 'Use your YubiKey to arm the selected plan and window.'
    : 'Use a YubiKey or passkey to arm the selected plan and window.';
  $('#arm-work button').textContent = required ? 'Touch YubiKey to allow' : 'Verify to arm';
}

async function saveArmingPolicy(ev) {
  const required = ev.currentTarget.checked;
  state.savingArmingPolicy = true;
  applySettingsGating();
  setStatus('#hardware-key-result', 'Saving arming policy…');
  const payload = { 'arming.require_hardware_key': String(required) };
  const save = () => api('/api/settings', { method: 'PUT', body: JSON.stringify(payload) });
  const prove = async () => {
    setStatus('#hardware-key-result', 'Verify with an existing arming key to allow passkeys.');
    payload.assertion = await proveKeyChange({ operation: 'allow_passkeys' });
  };
  try {
    if (!required && state.activeKeyCount > 0) await prove();
    try {
      await save();
    } catch (e) {
      if (required || payload.assertion || e.code !== 'arming_key_proof_required') throw e;
      await prove();
      await save();
    }
    applyArmingPolicy(required);
    setStatus('#hardware-key-result', required ? 'Hardware key required.' : 'Passkeys allowed.');
    await Promise.all([loadKeys(), loadAudit(), loadPlanPreview()]);
  } catch (e) {
    $('#require-hardware-key').checked = state.requireHardwareKey;
    setStatus('#hardware-key-result', e.message, true);
  } finally {
    state.savingArmingPolicy = false;
    applySettingsGating();
  }
}

const SETTINGS_OPTIONAL_TEXT_FIELDS = ['zip_code', 'schedule_scope_data'];

function collectSettingsPayload(form) {
  const loaded = state.settingsLoaded || {};
  const payload = {};
  for (const name of SETTINGS_BOOL_FIELDS) {
    const el = settingsField(form, name);
    if (!el) continue;
    const loadedBool = loaded[name] === 'true' || loaded[name] === true;
    if (el.checked !== loadedBool) payload[name] = el.checked;
  }
  for (const name of SETTINGS_SELECT_FIELDS) {
    const el = settingsField(form, name);
    if (!el || el.value === '') continue;
    const loadedValue = loaded[name] === undefined || loaded[name] === null ? '' : String(loaded[name]);
    if (el.value !== loadedValue) payload[name] = el.value;
  }
  for (const name of SETTINGS_TEXT_FIELDS) {
    const el = settingsField(form, name);
    if (!el) continue;
    const text = el.value.trim();
    const loadedText = loaded[name] === undefined || loaded[name] === null ? '' : String(loaded[name]).trim();
    if (text === loadedText) continue;
    if (text !== '') {
      payload[name] = text;
    } else if (SETTINGS_OPTIONAL_TEXT_FIELDS.includes(name)) {
      payload[name] = '';
    } else if (loadedText !== '') {
      return { payload: null, error: name };
    }
  }
  const clearSlack = settingsField(form, 'clear_slack_webhook');
  const slack = settingsField(form, 'slack_webhook_url');
  if (clearSlack && clearSlack.checked) {
    payload.slack_webhook_url = '';
  } else if (slack) {
    const text = slack.value.trim();
    const loadedSlack = loaded.slack_webhook_url || '';
    if (text !== '' && text !== '********' && text !== loadedSlack) {
      payload.slack_webhook_url = text;
    }
  }
  return { payload, error: null };
}

async function loadSettings() {
  const errorEl = $('#settings-error');
  try {
    const data = await api('/api/settings');
    applySettingsValues(data.settings || {});
    const resolved = $('#settings-resolved-temp');
    if (resolved) {
      resolved.textContent = data.resolved_temperature_unit
        ? `Resolved temperature unit: ${data.resolved_temperature_unit === 'c' ? 'Celsius (°C)' : 'Fahrenheit (°F)'}`
        : '';
    }
    if (errorEl) { errorEl.hidden = true; errorEl.textContent = ''; }
    applySettingsGating();
  } catch (e) {
    if (errorEl) { errorEl.hidden = false; errorEl.textContent = e.message; }
  }
}

function userIsDisabled(user) {
  if (typeof user.disabled === 'boolean') return user.disabled;
  return user.enabled === false;
}

async function patchUser(id, body) {
  return api(`/api/users/${encodeURIComponent(id)}`, {
    method: 'PATCH',
    body: JSON.stringify(body),
  });
}

async function loadUsers() {
  const body = $('#users-rows');
  const card = $('#users-card');
  if (!body || !card) return;
  if (state.meRole !== 'admin') { card.hidden = true; return; }
  card.hidden = false;
  try {
    const data = await api('/api/users');
    const users = Array.isArray(data) ? data : (data.users || []);
    body.replaceChildren();
    if (!users.length) {
      fillEmpty(body, 4, 'No users yet.');
      return;
    }
    for (const user of users) {
      const disabled = userIsDisabled(user);
      const isSelf = Boolean(state.meUsername) && user.username === state.meUsername;
      const tr = node('tr');
      tr.append(node('td', user.username));
      const roleTd = node('td');
      const select = node('select');
      select.setAttribute('aria-label', `Role for ${user.username}`);
      for (const roleName of ['admin', 'operator', 'viewer']) {
        const opt = node('option', roleName);
        opt.value = roleName;
        if (user.role === roleName) opt.selected = true;
        select.append(opt);
      }
      if (isSelf) {
        select.disabled = true;
        select.title = 'You cannot disable or demote your own admin account.';
      }
      select.addEventListener('change', async () => {
        const newRole = select.value;
        try {
          await patchUser(user.id, { role: newRole });
          notice(`Updated role for ${user.username} to ${newRole}.`);
          await loadUsers();
        } catch (e) {
          notice(e.message, true);
          await loadUsers();
        }
      });
      roleTd.append(select);
      tr.append(roleTd);
      const statusTd = node('td');
      statusTd.append(node('span', disabled ? 'Disabled' : 'Active', disabled ? 'pill danger' : 'pill online'));
      tr.append(statusTd);
      const actionsTd = node('td');
      const toggle = node('button', disabled ? 'Enable' : 'Disable', 'button small');
      toggle.type = 'button';
      toggle.setAttribute('aria-label', `${disabled ? 'Enable' : 'Disable'} ${user.username}`);
      if (isSelf) {
        toggle.disabled = true;
        toggle.title = 'You cannot disable or demote your own admin account.';
      }
      toggle.addEventListener('click', async () => {
        try {
          await patchUser(user.id, { disabled: !disabled });
          notice(disabled ? `Enabled ${user.username}.` : `Disabled ${user.username}.`);
          await loadUsers();
        } catch (e) {
          notice(e.message, true);
          await loadUsers();
        }
      });
      actionsTd.append(toggle);
      tr.append(actionsTd);
      body.append(tr);
    }
  } catch (e) {
    fillEmpty(body, 4, `Users unavailable: ${e.message}`);
  }
}

async function loadSettingsTab() {
  await loadSettings();
  if (state.meRole === 'admin') await loadUsers();
  else applySettingsGating();
}

function bytesToBase64(bytes) {
  let binary = '';
  for (const b of bytes) binary += String.fromCharCode(b);
  return btoa(binary).replace(/\+/g, '-').replace(/\//g, '_').replace(/=+$/, '');
}

function decode64(str) {
  return Uint8Array.from(atob(str.replace(/-/g, '+').replace(/_/g, '/')), (c) => c.charCodeAt(0));
}

function cbor(bytes) {
  let i = 0;
  function read() {
    const first = bytes[i++];
    const major = first >> 5;
    const ai = first & 31;
    let n;
    if (ai < 24) n = ai;
    else if (ai === 24) n = bytes[i++];
    else if (ai === 25) { n = (bytes[i] << 8) | bytes[i + 1]; i += 2; }
    else if (ai === 26) { n = new DataView(bytes.buffer, bytes.byteOffset + i, 4).getUint32(0); i += 4; }
    else if (ai === 27) { n = new DataView(bytes.buffer, bytes.byteOffset + i, 8).getBigUint64(0); i += 8; }
    else throw Error('Unsupported CBOR length');
    if (major === 0) return n;
    if (major === 1) return -1 - n;
    if (major === 2) { const v = bytes.slice(i, i + n); i += n; return v; }
    if (major === 3) { const v = new TextDecoder().decode(bytes.slice(i, i + n)); i += n; return v; }
    if (major === 4) { const a = []; for (let j = 0; j < n; j++) a.push(read()); return a; }
    if (major === 5) { const m = new Map(); for (let j = 0; j < n; j++) m.set(read(), read()); return m; }
    if (major === 7 && ai === 20) return false;
    if (major === 7 && ai === 21) return true;
    if (major === 7 && ai === 22) return null;
    throw Error('Unsupported CBOR value');
  }
  return { value: read(), offset: i };
}

function formData(form) {
  return Object.fromEntries(new FormData(form).entries());
}

async function refreshAll() {
  await loadIdentity();
  await Promise.all([
    loadSettings().then(loadKeys),
    loadStop(),
    loadRecovery(),
    loadFleet(),
    loadStandards(),
    loadDrift(),
    loadAudit(),
    loadRollouts(),
    state.activeTab === 'overview' ? loadOverview() : null,
  ]);
  updateFreshness();
}

function bindEvents() {
  bindOverview();
  for (const tabBtn of $$('.tab')) {
    tabBtn.addEventListener('click', () => switchTab(tabBtn.dataset.tab));
  }

  for (const statBtn of $$('.stat-card')) {
    statBtn.addEventListener('click', () => {
      if (statBtn.dataset.jumpTab) switchTab(statBtn.dataset.jumpTab);
      if (statBtn.dataset.fleetFilter) setFleetStatus(statBtn.dataset.fleetFilter);
      if (statBtn.dataset.driftJump) {
        $('#drift-filter').value = statBtn.dataset.driftJump;
        loadDrift();
      }
    });
  }

  bindRowMenu();
  $('#fleet-site-filter').addEventListener('change', renderFleet);
  $('#fleet-search').addEventListener('input', renderFleet);
  for (const chip of $$('[data-fleet-chip]')) {
    chip.addEventListener('click', () => setFleetStatus(chip.dataset.fleetChip));
  }
  for (const sel of ['#config-diff-a', '#config-diff-b']) {
    const el = $(sel);
    if (el) el.addEventListener('change', loadConfigDiff);
  }
  const editCancel = $('#edit-device-cancel');
  if (editCancel) editCancel.addEventListener('click', () => $('#edit-device-dialog').close());
  const editForm = $('#edit-device-form');
  if (editForm) {
    editForm.addEventListener('submit', async (ev) => {
      ev.preventDefault();
      const formEl = ev.currentTarget;
      const f = formData(formEl);
      const user = (f.username || '').trim();
      const pass = f.password || '';
      if (Boolean(user) !== Boolean(pass)) {
        const message = 'Enter both username and password, or leave both blank to keep existing credentials.';
        $('#edit-device-dialog-error').textContent = message;
        notice(message, true);
        return;
      }
      const payload = {
        ip: f.ip.trim(),
        role: f.role,
        parent_device_id: f.parent_device_id ? Number(f.parent_device_id) : null,
      };
      if (f.site_id) payload.site_id = Number(f.site_id);
      if (user) payload.username = user;
      if (pass) payload.password = pass;
      try {
        await api(`/api/devices/${encodeURIComponent(state.editingDeviceId)}`, {
          method: 'PUT',
          body: JSON.stringify(payload),
        });
        $('#edit-device-dialog').close();
        notice(`Updated ${payload.ip}.`);
        await loadFleet();
      } catch (e) {
        $('#edit-device-dialog-error').textContent = e.message;
      }
    });
  }
  $('#refresh-fleet').addEventListener('click', () => {
    resetFleetRefreshTicks();
    loadFleet();
  });
  $('#refresh-drift').addEventListener('click', loadDrift);
  $('#refresh-audit').addEventListener('click', loadAudit);
  $('#refresh-all').addEventListener('click', refreshAll);
  $('#settings-refresh').addEventListener('click', loadSettingsTab);
  $('#require-hardware-key').addEventListener('change', saveArmingPolicy);
  $('#settings-form').addEventListener('submit', async (ev) => {
    ev.preventDefault();
    const formEl = ev.currentTarget;
    const errorEl = $('#settings-error');
    if (errorEl) { errorEl.hidden = true; errorEl.textContent = ''; }
    const { payload, error } = collectSettingsPayload(formEl);
    if (error) {
      const message = `Please enter a value for ${error}.`;
      if (errorEl) { errorEl.hidden = false; errorEl.textContent = message; }
      setStatus('#settings-message', message, true);
      const fieldEl = settingsField(formEl, error);
      if (fieldEl) fieldEl.focus();
      return;
    }
    if (!payload || !Object.keys(payload).length) {
      setStatus('#settings-message', 'No settings changed.');
      return;
    }
    const saveBtn = $('#settings-save');
    if (saveBtn) saveBtn.disabled = true;
    try {
      await api('/api/settings', { method: 'PUT', body: JSON.stringify(payload) });
      setStatus('#settings-message', 'Settings saved.');
      notice('Settings saved.');
      await Promise.all([loadSettings(), loadPlanPreview(), loadNextFirmwareWindow()]);
    } catch (e) {
      if (errorEl) { errorEl.hidden = false; errorEl.textContent = e.message; }
      setStatus('#settings-message', '', true);
    } finally {
      if (saveBtn) saveBtn.disabled = false;
    }
  });
  $('#create-user-form').addEventListener('submit', async (ev) => {
    ev.preventDefault();
    const formEl = ev.currentTarget;
    const f = formData(formEl);
    const username = (f.username || '').trim();
    const errorEl = $('#users-error');
    if (errorEl) { errorEl.hidden = true; errorEl.textContent = ''; }
    const createBtn = $('#create-user-btn');
    if (createBtn) createBtn.disabled = true;
    try {
      await api('/api/users', json({ username, password: f.password || '', role: f.role }));
      const passwordEl = formEl.querySelector('#create-password');
      if (passwordEl) passwordEl.value = '';
      formEl.reset();
      setStatus('#users-message', `Created ${username}.`);
      notice(`Created user ${username}.`);
      await loadUsers();
    } catch (e) {
      if (errorEl) { errorEl.hidden = false; errorEl.textContent = e.message; }
    } finally {
      if (createBtn) createBtn.disabled = false;
    }
  });
  $('#drift-filter').addEventListener('change', loadDrift);
  $('#standards-scope').addEventListener('change', loadStandards);

  $('#config-preview [name=level]').addEventListener('change', populateConfigTarget);
  $('#rollout-site-filter').addEventListener('change', renderRolloutDevices);
  $('#rollout-select-all').addEventListener('change', (ev) => {
    const checked = ev.currentTarget.checked;
    for (const box of $$('#rollout-devices input[type=checkbox]')) box.checked = checked;
  });
  $('#config-view-close').addEventListener('click', () => $('#config-view-dialog').close());

  // Stop and resume dialogs
  const openResume = () => {
    $('#resume-dialog-error').textContent = '';
    $('#resume-form').reset();
    $('#resume-dialog').showModal();
  };
  $('#stop-action').addEventListener('click', () => {
    if (state.stopStopped) {
      openResume();
      return;
    }
    $('#stop-dialog-error').textContent = '';
    $('#stop-form').reset();
    $('#stop-dialog').showModal();
  });
  $('#stop-resume').addEventListener('click', openResume);
  $('#resume-cancel').addEventListener('click', () => $('#resume-dialog').close());
  $('#resume-form').addEventListener('submit', async (ev) => {
    ev.preventDefault();
    const formEl = ev.currentTarget;
    const reason = formData(formEl).reason.trim();
    if (!reason) return;
    try {
      await api('/api/config/stop', json({ stopped: false, reason }));
      $('#resume-dialog').close();
      await loadStop();
      notice('Global Stop cleared. Operations resumed.');
    } catch (e) {
      $('#resume-dialog-error').textContent = e.message;
    }
  });
  $('#stop-cancel').addEventListener('click', () => $('#stop-dialog').close());
  $('#stop-form').addEventListener('submit', async (ev) => {
    ev.preventDefault();
    const formEl = ev.currentTarget;
    const reason = formData(formEl).reason.trim();
    if (!reason) return;
    try {
      await api('/api/config/stop', json({ stopped: true, reason }));
      $('#stop-dialog').close();
      await loadStop();
      notice('Global Stop activated.');
    } catch (e) {
      $('#stop-dialog-error').textContent = e.message;
    }
  });

  // Reusable confirm dialog
  $('#confirm-cancel').addEventListener('click', () => {
    state.confirmCallback = null;
    $('#confirm-dialog').close();
  });
  $('#confirm-accept').addEventListener('click', async () => {
    const fn = state.confirmCallback;
    state.confirmCallback = null;
    $('#confirm-dialog').close();
    if (!fn) return;
    try {
      await fn();
    } catch (e) {
      notice(e.message, true);
    }
  });

  // Recovery setup & verify
  $('#recovery-setup-btn').addEventListener('click', async () => {
    setStatus('#recovery-status-msg', '');
    try {
      const reset = $('#recovery-verify-form').hidden === false;
      const res = await api('/api/recovery/setup', json({ reset_unverified: reset }));
      $('#recovery-key-value').textContent = res.recovery_key;
      $('#recovery-generated').hidden = false;
      $('#recovery-verify-form').hidden = false;
      setStatus('#recovery-status-msg', 'Recovery key generated. Save it securely, then paste below to verify.');
    } catch (e) {
      setStatus('#recovery-status-msg', e.message, true);
    }
  });
  $('#recovery-copy-btn').addEventListener('click', async () => {
    const key = $('#recovery-key-value').textContent;
    if (!key) return;
    try {
      await navigator.clipboard.writeText(key);
      setStatus('#recovery-status-msg', 'Recovery key copied to clipboard.');
    } catch {
      setStatus('#recovery-status-msg', 'Select and copy the key manually.', true);
    }
  });
  $('#recovery-verify-form').addEventListener('submit', async (ev) => {
    ev.preventDefault();
    const formEl = ev.currentTarget;
    try {
      await api('/api/recovery/verify', json({ recovery_key: formData(formEl).recovery_key.trim() }));
      formEl.reset();
      $('#recovery-generated').hidden = true;
      await loadRecovery();
      notice('Encrypted secret store verified and unlocked.');
    } catch (e) {
      setStatus('#recovery-status-msg', e.message, true);
    }
  });

  // Add site dialog
  $('#open-site-dialog').addEventListener('click', () => {
    $('#site-dialog-error').textContent = '';
    $('#site-form').reset();
    $('#site-dialog').showModal();
  });
  $('#site-cancel').addEventListener('click', () => $('#site-dialog').close());
  $('#site-form').addEventListener('submit', async (ev) => {
    ev.preventDefault();
    const formEl = ev.currentTarget;
    try {
      const created = await api('/api/sites', json({ name: formData(formEl).name.trim() }));
      $('#site-dialog').close();
      await loadFleet();
      notice(`Site "${created.name || 'created'}" added.`);
    } catch (e) {
      $('#site-dialog-error').textContent = e.message;
    }
  });

  $('#step-recovery-go').addEventListener('click', () => {
    switchTab('fleet');
    $('#recovery-panel').scrollIntoView({ behavior: 'smooth' });
  });
  $('#step-yubikey-go').addEventListener('click', () => switchTab('arming'));
  $('#step-device-go').addEventListener('click', openDeviceModal);

  // Each probe belongs to one submission. An edit or a retry invalidates the old result.
  $('#open-device-dialog').addEventListener('click', openDeviceModal);
  $('#device-cancel').addEventListener('click', () => $('#device-dialog').close());
  $('#device-dialog').addEventListener('close', () => {
    resetDeviceTrustPanel();
    $('#device-form').reset();
    $('#device-dialog-error').textContent = '';
  });
  const logoutForm = $('form[action="/logout"]');
  if (logoutForm) logoutForm.addEventListener('submit', stopFleetRefresh);
  async function runDeviceProbe(payload) {
    resetDeviceTrustPanel();
    state.pendingProbe = payload;
    $('#device-form button[type=submit]').hidden = true;
    $('#device-trust-panel').hidden = false;
    $('#device-probe-status').textContent = 'Checking the device fingerprint…';
    try {
      const probed = await api('/api/devices/probe-tls', json({ ip: payload.ip }));
      if (state.pendingProbe !== payload) return;
      const { ip, pin_transport, port, fingerprint } = probed;
      const endpoint = { ip, pin_transport, port };
      if (!((pin_transport === 'tls' && port === 443) || (pin_transport === 'ssh' && port === 22))
          || !/^[0-9a-f]{64}$/i.test(fingerprint)) {
        throw Error('Manager could not verify the endpoint. Retry the check.');
      }
      $('#device-trust-fingerprint').textContent = fingerprint;
      $('#device-trust-row').hidden = false;
      $('#device-probe-status').textContent = `Check the ${trustLabel(endpoint)} against a trusted record.`;
      $('#device-trust-connect').hidden = false;
      state.pendingProbe = { ...payload, approved_fingerprint: fingerprint, approved_endpoint: endpoint };
    } catch (e) {
      if (state.pendingProbe !== payload) return;
      $('#device-probe-status').textContent = e.message;
      if (e.code === 'https_disabled') {
        showHttpsDisabledBanner(e.ip || payload.ip);
      }
      $('#device-trust-anyway').hidden = false;
    }
  }
  $('#device-form').addEventListener('input', resetDeviceTrustPanel);
  $('#device-form').addEventListener('submit', async (ev) => {
    ev.preventDefault();
    const f = formData(ev.currentTarget);
    $('#device-dialog-error').textContent = '';
    resetDeviceTrustPanel();
    const payload = {
      ip: f.ip.trim(),
      username: f.username.trim(),
      password: f.password,
    };
    await runDeviceProbe(payload);
  });
  $('#device-probe-retry').addEventListener('click', async () => {
    if (!state.pendingProbe) return;
    const { ip, username, password } = state.pendingProbe;
    await runDeviceProbe({ ip, username, password });
  });
  $('#device-trust-connect').addEventListener('click', async () => {
    if (!state.pendingProbe?.approved_endpoint) return;
    $('#device-dialog-error').textContent = '';
    try {
      await submitDevice(state.pendingProbe, true);
    } catch (e) {
      $('#device-dialog-error').textContent = e.message;
    }
  });
  $('#device-trust-anyway').addEventListener('click', async () => {
    if (!state.pendingProbe) return;
    $('#device-dialog-error').textContent = '';
    const { ip, username, password } = state.pendingProbe;
    try {
      await submitDevice({ ip, username, password }, false);
    } catch (e) {
      $('#device-dialog-error').textContent = e.message;
    }
  });
  $('#device-trust-back').addEventListener('click', () => {
    resetDeviceTrustPanel();
  });

  $('#key-register').addEventListener('submit', async (ev) => {
    ev.preventDefault();
    const button = $('#key-register button');
    button.disabled = true;
    setStatus('#key-result', '');
    try {
      if (!navigator.credentials) throw Error('This browser does not support WebAuthn.');
      const challenge = await api('/api/arming/keys/challenge', json({}));
      const required = challenge.require_hardware_key !== false;
      applyArmingPolicy(required);
      const label = required ? 'YubiKey' : 'Passkey';
      const userId = new Uint8Array(8);
      new DataView(userId.buffer).setBigUint64(0, BigInt(challenge.id));
      const credential = await navigator.credentials.create({
        publicKey: {
          challenge: decode64(challenge.challenge),
          rp: { id: location.hostname, name: 'SixtyOps Manager' },
          user: { id: userId, name: state.meUsername, displayName: state.meUsername },
          pubKeyCredParams: [{ type: 'public-key', alg: -7 }],
          attestation: required ? 'direct' : 'none',
          authenticatorSelection: {
            ...(required ? { authenticatorAttachment: 'cross-platform' } : {}),
            residentKey: required ? 'discouraged' : 'preferred',
            userVerification: 'required',
          },
          timeout: 60000,
        },
      });
      const parsed = cbor(new Uint8Array(credential.response.attestationObject)).value;
      const authData = parsed.get('authData');
      const stmt = parsed.get('attStmt');
      const coseStart = 55 + new DataView(authData.buffer, authData.byteOffset, authData.byteLength).getUint16(53);
      const keyMap = cbor(authData.slice(coseStart)).value;
      const x = keyMap.get(-2);
      const y = keyMap.get(-3);
      if (!(x instanceof Uint8Array) || !(y instanceof Uint8Array) || x.length !== 32 || y.length !== 32) {
        throw Error('Invalid P-256 public key');
      }
      const publicKey = new Uint8Array(65);
      publicKey[0] = 4;
      publicKey.set(x, 1);
      publicKey.set(y, 33);
      const x5c = stmt.get('x5c') || [];
      let assertion;
      if (challenge.active_key_count > 0) {
        setStatus('#key-result', 'Verify with an existing arming key to finish registration.');
        assertion = await proveKeyChange({ operation: 'enroll' });
      }
      const registered = await api('/api/arming/keys', json({
        challenge_id: challenge.id,
        credential_id: bytesToBase64(new Uint8Array(credential.rawId)),
        public_key_sec1: bytesToBase64(publicKey),
        client_data_json: bytesToBase64(new Uint8Array(credential.response.clientDataJSON)),
        authenticator_data: bytesToBase64(authData),
        attestation_x5c: x5c.map(bytesToBase64),
        attestation_signature: bytesToBase64(stmt.get('sig') || new Uint8Array()),
        attestation_format: parsed.get('fmt'),
        label,
        assertion,
      }));
      const message = registered.hardware_attested ? 'Hardware key registered.' : 'Passkey registered.';
      setStatus('#key-result', message);
      notice(message);
      await loadKeys();
    } catch (e) {
      setStatus('#key-result', e.message, true);
      notice(e.message, true);
    } finally {
      button.disabled = state.meRole !== 'admin';
    }
  });

  $('#hero-arm').addEventListener('click', heroArm);
  $('#firmware-fetch').addEventListener('click', fetchFirmware);
  $('#hero-manual').addEventListener('click', () => {
    $('#firmware-advanced').open = true;
    focusField('#rollout-create [name=sha256]');
  });

  $('#arm-work').addEventListener('submit', async (ev) => {
    ev.preventDefault();
    const formEl = ev.currentTarget;
    setStatus('#grant-result', '');
    try {
      const form = formData(formEl);
      const result = await armPlan(form.plan_digest, form.window_key);
      setStatus('#grant-result', `Grant #${value(result, 'id')} active · expires ${formatTime(result.expires_at)}`);
      notice(`Armed Grant #${value(result, 'id')}.`);
    } catch (e) {
      setStatus('#grant-result', e.message, true);
      notice(e.message, true);
    }
  });

  // Safe config preview
  const configStandard = (f) => {
    let standard = {};
    if (f.standard && f.standard.trim()) {
      standard = JSON.parse(f.standard);
    } else {
      if (f.ntp && f.ntp.trim()) standard.ntp = f.ntp.trim();
      if (f.syslog && f.syslog.trim()) standard.syslog = f.syslog.trim();
    }
    return standard;
  };
  const configScope = (f) => ({
    level: f.level,
    id: f.level === 'global' ? 'all' : String(f.target || '').trim(),
  });

  $('#save-standard').addEventListener('click', async () => {
    const f = formData($('#config-preview'));
    const result = $('#config-result');
    try {
      const standard = configStandard(f);
      if (!Object.keys(standard).length) throw Error('Enter a time server, a log server, or custom settings JSON first.');
      const scope = configScope(f);
      if (!scope.id) throw Error('Pick a target for this standard first.');
      await api('/api/standards', json({ scope, fields: standard }));
      result.replaceChildren(node('p', 'Standard saved.', 'notice-ok'));
      notice('Standard saved.');
      await loadStandards();
      await loadDrift();
    } catch (e) {
      result.replaceChildren(node('p', `Save as standard failed: ${e.message}`, 'notice-error'));
      notice(e.message, true);
    }
  });

  $('#config-preview').addEventListener('submit', async (ev) => {
    ev.preventDefault();
    const formEl = ev.currentTarget;
    const f = formData(formEl);
    const result = $('#config-result');
    try {
      const standard = configStandard(f);
      const scope = configScope(f);
      if (!scope.id) throw Error('Pick a target for this preview first.');
      const draft = { scope, apply_method: f.apply_method, standard };
      const preview = await api('/api/config-jobs/preview', json(draft));
      result.replaceChildren(node('span', `Classification: ${value(preview, 'change_class')}`, 'pill ' + (preview.change_class === 'Safe' ? 'safe' : 'unknown')));
      for (const target of preview.targets || []) {
        result.append(node('div', `${value(target, 'vendor')} ${value(target, 'model')} · ${value(target, 'class')} · ${target.held ? 'Held' : 'Eligible'}`, 'item'));
      }
      if (preview.proof && preview.change_class === 'Safe') {
        const actions = node('div', '', 'actions wrap');
        const approve = node('button', 'Approve preview', 'button primary small');
        approve.type = 'button';
        approve.addEventListener('click', async () => {
          try {
            const approved = await api('/api/config-jobs/approve', {
              ...json({ draft, proof: preview.proof }),
              headers: { 'Idempotency-Key': crypto.randomUUID() },
            });
            const jobId = value(approved, 'job_id', 'id');
            result.append(node('p', `Approved job #${jobId}`, 'notice-ok'));
            const run = node('button', 'Run approved job', 'button small');
            run.type = 'button';
            run.addEventListener('click', async () => {
              try {
                const outcome = await api(`/api/config-jobs/${encodeURIComponent(jobId)}/run`, json({}));
                result.append(node('pre', JSON.stringify(outcome, null, 2), 'mono-code'));
              } catch (e) {
                result.append(node('p', `Run held: ${e.message}`, 'notice-error'));
              }
            });
            actions.append(run);
            const armApproved = node('button', 'Arm this plan', 'button primary small');
            armApproved.type = 'button';
            armApproved.addEventListener('click', () => {
              const digestVal = value(approved, 'plan_digest') !== '—' ? value(approved, 'plan_digest') : value(preview, 'plan_digest');
              const windowVal = value(approved, 'window_key') !== '—'
                ? value(approved, 'window_key')
                : (preview.window && preview.window.start_date) || $('#arm-work [name=window_key]').value;
              $('#arm-work [name=plan_digest]').value = digestVal;
              $('#arm-work [name=window_key]').value = windowVal;
              $('#arm-summary').textContent = `Allowing Config Job #${jobId} for window ${windowVal}. Verify with an arming key to allow this settings change.`;
              switchTab('arming');
              notice(`Ready to arm Config Job #${jobId}.`);
            });
            actions.append(armApproved);
            notice(`Config job #${jobId} approved.`);
          } catch (e) {
            notice(e.message, true);
          }
        });
        actions.append(approve);

        const arm = node('button', 'Arm this plan', 'button small');
        arm.type = 'button';
        arm.addEventListener('click', () => {
          $('#arm-work [name=plan_digest]').value = value(preview, 'plan_digest');
          if (preview.window && preview.window.start_date) {
            $('#arm-work [name=window_key]').value = preview.window.start_date;
          }
          $('#arm-summary').textContent = `Allowing safe settings change (${scope.level} ${scope.id}, ${f.apply_method}).`;
          switchTab('arming');
          notice('Ready to arm this settings change.');
        });
        actions.append(arm);
        result.append(actions);
      } else {
        result.append(node('span', 'Unknown or held capability. Approval is unavailable.', 'pill unknown'));
      }
    } catch (e) {
      result.replaceChildren(node('p', `Preview failed: ${e.message}`, 'notice-error'));
    }
  });

  // Firmware upload, approve, rollout
  const dropzone = $('#firmware-dropzone');
  const fileInput = $('#firmware-upload [name=file]');
  const fileInfo = $('#firmware-file-info');
  let droppedFirmwareFile = null;
  const showSelectedFile = () => {
    const file = (fileInput && fileInput.files && fileInput.files[0]) || droppedFirmwareFile;
    if (fileInfo) fileInfo.textContent = file ? `${file.name} · ${formatBytes(file.size)}` : 'No file selected.';
  };
  if (fileInput) {
    fileInput.addEventListener('change', () => {
      droppedFirmwareFile = null;
      showSelectedFile();
    });
  }
  if (dropzone && fileInput) {
    for (const eventName of ['dragenter', 'dragover']) {
      dropzone.addEventListener(eventName, (ev) => {
        ev.preventDefault();
        dropzone.classList.add('dragover');
      });
    }
    for (const eventName of ['dragleave', 'drop']) {
      dropzone.addEventListener(eventName, (ev) => {
        ev.preventDefault();
        dropzone.classList.remove('dragover');
        if (eventName === 'drop') {
          const dropped = ev.dataTransfer && ev.dataTransfer.files && ev.dataTransfer.files[0];
          if (dropped) {
            droppedFirmwareFile = dropped;
            try {
              const transfer = new DataTransfer();
              transfer.items.add(dropped);
              fileInput.files = transfer.files;
            } catch {
              // Some browsers reject assigning to fileInput.files; the
              // submit handler falls back to droppedFirmwareFile.
            }
            showSelectedFile();
          }
        }
      });
    }
  }

  $('#firmware-upload').addEventListener('reset', () => {
    droppedFirmwareFile = null;
    showSelectedFile();
  });

  $('#firmware-upload').addEventListener('submit', async (ev) => {
    ev.preventDefault();
    const formEl = ev.currentTarget;
    const submitBtn = formEl.querySelector('button[type="submit"]');
    if (submitBtn) submitBtn.disabled = true;
    setStatus('#firmware-upload-status', '');
    try {
      const data = new FormData(formEl);
      const picked = fileInput?.files?.[0] || droppedFirmwareFile;
      if (picked) data.set('file', picked);
      const file = data.get('file');
      if (!(file instanceof File) || !file.size) throw Error('Select a non-empty firmware file.');
      if (!crypto.subtle) throw Error('SHA-256 hashing requires HTTPS or localhost.');
      const digest = Array.from(
        new Uint8Array(await crypto.subtle.digest('SHA-256', await file.arrayBuffer())),
        (b) => b.toString(16).padStart(2, '0'),
      ).join('');
      data.set('sha256', digest);
      const response = await fetch('/api/upload-firmware', { method: 'POST', credentials: 'same-origin', body: data });
      if (!response.ok) {
        let msg = `Request failed (${response.status})`;
        try { const body = await response.json(); if (body.detail) msg = body.detail; } catch {}
        throw Error(msg);
      }
      $('#firmware-approve [name=sha256]').value = digest;
      $('#rollout-create [name=sha256]').value = digest;
      setStatus('#firmware-upload-status', `Uploaded (${digest.slice(0, 12)}…) · SHA-256 prefilled below.`);
      notice(`Firmware uploaded (${digest.slice(0, 12)}…).`);
      formEl.reset();
      droppedFirmwareFile = null;
      showSelectedFile();
      await loadFirmwareCatalog();
    } catch (e) {
      setStatus('#firmware-upload-status', e.message, true);
      notice(e.message, true);
    } finally {
      if (submitBtn) submitBtn.disabled = false;
    }
  });

  $('#firmware-approve').addEventListener('submit', async (ev) => {
    ev.preventDefault();
    const formEl = ev.currentTarget;
    setStatus('#firmware-approve-status', '');
    try {
      const f = formData(formEl);
      const allow_downgrade = Boolean(formEl.elements.allow_downgrade?.checked);
      await api('/api/firmware/approve', json({
        sha256: f.sha256.trim(),
        vendor: f.vendor,
        model: f.model.trim(),
        running_version: f.running_version.trim(),
        target_version: f.target_version.trim(),
        allow_downgrade,
      }));
      if (formEl.elements.allow_downgrade) formEl.elements.allow_downgrade.checked = false;
      setStatus('#firmware-approve-status', 'Firmware upgrade path approved.');
      notice('Firmware release approved.');
      await loadFirmwareCatalog();
    } catch (e) {
      setStatus('#firmware-approve-status', e.message, true);
      notice(e.message, true);
    }
  });

  $('#rollout-schedule-mode').addEventListener('change', (ev) => {
    ev.currentTarget.dataset.touched = 'true';
    syncRolloutScheduleMode();
  });
  $('#rollout-window-retry').addEventListener('click', loadNextFirmwareWindow);
  $('#rollout-create').addEventListener('submit', async (ev) => {
    ev.preventDefault();
    const formEl = ev.currentTarget;
    setStatus('#rollout-status', '');
    try {
      const f = formData(formEl);
      const ids = $$('#rollout-devices input[type=checkbox]:checked')
        .map((el) => Number(el.value))
        .filter((n) => Number.isInteger(n) && n > 0);
      if (!ids.length) throw Error('Select at least one radio to update.');
      const windowFields = f.schedule_mode === 'scheduled'
        ? { scheduled: true }
        : {
          window_key: f.window_key.trim(),
          cutoff_utc_ms: Date.now() + Number(f.cutoff_minutes || 120) * 60 * 1000,
        };
      const result = await api('/api/firmware/rollouts', json({
        sha256: f.sha256.trim(),
        device_ids: ids,
        ...windowFields,
        ramp_ordinal: Number(f.ramp_ordinal || 1),
      }));
      await loadRollouts();
      setStatus('#rollout-status', `Rollout #${value(result, 'id', 'rollout_id')} created.`);
      notice(`Rollout #${value(result, 'id', 'rollout_id')} created.`);
    } catch (e) {
      setStatus('#rollout-status', e.message, true);
      notice(e.message, true);
    }
  });

  $('#backup-create').addEventListener('click', async () => {
    const resultEl = $('#backup-result');
    resultEl.replaceChildren();
    resultEl.className = '';
    try {
      const result = await api('/api/backups', json({}));
      const backupId = result.backup_id ?? result.id;
      resultEl.replaceChildren(node('span', `Encrypted backup created: ${value(result, 'backup_id', 'id')}`, 'notice-ok'));
      if (backupId !== undefined && backupId !== null && backupId !== '') {
        const link = node('a', 'Download backup', 'button small backup-download');
        link.setAttribute('href', `/api/backups/${encodeURIComponent(backupId)}/download`);
        resultEl.append(link);
      }
      notice('Encrypted backup created.');
      await loadAudit();
    } catch (e) {
      setStatus('#backup-result', e.message, true);
      notice(e.message, true);
    }
  });
}

async function start() {
  window.addEventListener('beforeunload', () => {
    state.wsDisabled = true;
    if (state.wsReconnectTimer) {
      window.clearTimeout(state.wsReconnectTimer);
      state.wsReconnectTimer = null;
    }
    if (state.wsRefreshTimer) {
      window.clearTimeout(state.wsRefreshTimer);
      state.wsRefreshTimer = null;
    }
    if (state.ws) {
      try { state.ws.close(); } catch { /* socket already closing */ }
    }
  });
  bindEvents();
  const utc = new Date().toISOString().slice(0, 10);
  $('#arm-work [name=window_key]').value = utc;
  $('#rollout-create [name=window_key]').value = utc;
  await refreshAll();
  const requested = location.hash.slice(1);
  if ($$('.tab').some((tab) => tab.dataset.tab === requested)) switchTab(requested);
  else if ($('#onboarding-strip').hidden && state.meRole === 'admin' && state.activeTab === 'fleet') switchTab('overview');
  connectLiveWs();
  window.setInterval(loadStop, 15000);
  document.addEventListener('visibilitychange', updateFleetAutoRefresh);
}

document.addEventListener('DOMContentLoaded', start);
