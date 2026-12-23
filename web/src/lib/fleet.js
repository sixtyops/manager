import { shortTime } from './api.js';

function versionParts(value, vendor) {
  const match = /^(\d+\.\d+(?:\.\d+){0,2})(?:[-._ ]?(beta|rc)(?:[-._]?(\d+))?|(STA))?$/i.exec(
    value?.trim().replace(' rev ', '.'),
  );
  if (!match) return null;
  const [, core, channel, index, sta] = match;
  const parts = core.split('.');
  if (parts.length === 2 && vendor === 'cambium') parts.push('0');
  if (parts.length < 3 || (sta && vendor !== 'cambium')) return null;
  if (vendor === 'tachyon' && (parts.length !== 4 || channel)) return null;
  if (
    ![...parts, index ?? '0'].every((part) => /^(0|[1-9]\d*)$/.test(part) && Number(part) <= 4294967295)
  )
    return null;
  const rank = channel ? (channel.toLowerCase() === 'beta' ? 0 : 1) : 2;
  // Match Rust order: release, then channel, then build. 4.1.3.2-RC1 is below 4.1.3.1.
  const numbers = parts.map(Number);
  return {
    sta: !!sta,
    numbers: [...numbers.slice(0, 3), rank, Number(index ?? -1), ...numbers.slice(3)],
  };
}

export function firmwareState(running, target, vendor) {
  if (!target) return 'No target';
  const current = versionParts(running, vendor);
  const desired = versionParts(target, vendor);
  if (
    !current ||
    !desired ||
    current.sta !== desired.sta ||
    current.numbers.length !== desired.numbers.length
  )
    return 'Unknown';
  const delta = current.numbers.map((part, i) => part - desired.numbers[i]).find(Boolean);
  return !delta ? 'On target' : delta < 0 ? 'Out of date' : 'Above target';
}

function firmwareTitle(state, running, target, family) {
  const version = running ? 'Running ' + running : 'Running version unavailable';
  switch (state) {
    case 'On target':
      return 'Up to date (' + running + ')';
    case 'Out of date':
      return 'Update pending: ' + running + ' → ' + target;
    case 'Above target':
      return `Ahead of target (running ${running}, target ${target}, ${family.target.downgrade_confirmed ? 'downgrade confirmed' : 'downgrades off'})`;
    case 'No target':
      return version + (family ? ' · No firmware target set' : ' · No matching firmware family');
    case 'Target unavailable':
      return version + ' · Firmware target unavailable';
    default:
      return version + ' · Target ' + target + (running ? ' · Cannot compare versions' : '');
  }
}

export function deviceStatus(d) {
  const trust =
    d.pin_transport === 'ssh'
      ? 'SSH host key'
      : d.pin_transport === 'tls'
        ? 'TLS certificate'
        : 'Device fingerprint';
  if (d.pending_fingerprint)
    return { icon: 'untrusted', label: 'Untrusted', title: trust + ' awaiting approval' };
  if (d.status === 'offline') return { icon: 'offline', label: 'Disconnected', title: 'Offline' };
  if (d.last_error || d.snmp_location_mismatch)
    return {
      icon: 'warning',
      label: 'Needs attention',
      title: d.last_error
        ? 'Device error: ' + d.last_error.replaceAll('_', ' ')
        : 'SNMP location differs from assigned site',
    };
  if (d.status === 'online') return { icon: 'connected', label: 'Connected', title: 'Online' };
  return { icon: 'unknown', label: 'Status unknown', title: 'No recent connection status' };
}

export function hintTip(parent) {
  return `Reported by ${parent?.ip ? 'AP ' + parent.ip : 'parent AP'}. Unverified until Manager polls this radio directly.`;
}

// Display-only labels for CPEs the AP reported but Manager has not verified.
export function peerDisplay(d, parent) {
  const hint = d.peer_hint ?? null;
  const unverified = !!hint || d.model === 'unknown';
  const model = d.model === 'unknown' ? '' : d.model;
  return {
    hinted: !!hint,
    unverified,
    tip: hint ? hintTip(parent) : undefined,
    name: hint?.system_name,
    model: hint ? (hint.model ?? '—') : model || '—',
    firmware: hint ? (hint.firmware ?? '—') : d.firmware_version || '—',
  };
}

export function fleetRows(site, families) {
  function row(d, parent) {
    const family = families?.find(
      (family) => family.vendor === d.vendor?.toLowerCase() && family.models.includes(d.model),
    );
    const target = family?.target?.version;
    const state = families
      ? firmwareState(d.firmware_version, target, family?.vendor)
      : 'Target unavailable';
    const health = deviceStatus(d);
    const firmware = firmwareTitle(state, d.firmware_version, target, family);
    const search = [
      site.name,
      d.ip,
      d.hostname,
      d.vendor,
      d.model,
      d.peer_hint?.model,
      d.peer_hint?.firmware,
      d.peer_hint?.system_name,
      d.role,
      d.firmware_version,
      target,
      d.status,
      d.last_error?.replaceAll('_', ' '),
    ]
      .join(' ')
      .toLowerCase();
    const snoozed = !!(d.snooze_until || site.snooze_until);
    return { d, parent, family, target, state, firmware, health, search, snoozed };
  }
  return [
    ...site.routers.map((d) => row(d)),
    ...site.switches.map((d) => row(d)),
    ...site.aps.flatMap((ap) => [row(ap), ...ap.cpes.map((child) => row(child, ap))]),
    ...site.unlinked_cpes.map((d) => row(d)),
  ];
}

export function filterRows(rows, filter, term, extra = {}) {
  return rows.filter(({ d, health, state, search, snoozed }) => {
    if (!search.includes(term) && !health.label.toLowerCase().startsWith(term)) return false;
    if (extra.vendor && d.vendor?.toLowerCase() !== extra.vendor) return false;
    if (extra.role && d.role !== extra.role) return false;
    switch (filter) {
      case 'Snoozed':
        return snoozed;
      case 'Needs attention':
        return health.icon !== 'connected';
      case 'Needs trust':
        return !!d.pending_fingerprint;
      case 'Offline':
        return d.status === 'offline';
      case 'Offline CPEs':
        return d.role === 'cpe' && d.status === 'offline';
      case 'No target':
      case 'Out of date':
        return state === filter;
      default:
        return true;
    }
  });
}

export function snoozeLabel(item) {
  if (!item.snooze_until) return '';
  const date = new Date(item.snooze_until * 1000).toLocaleDateString('en-US', {
    month: 'short',
    day: 'numeric',
    timeZone: 'UTC',
  });
  return 'Snoozed until ' + date + (item.snooze_reason ? ' — ' + item.snooze_reason : '');
}

// Show Retry poll only for admins, when a poll error has pushed the next poll over a minute away.
export function canRetryPoll(d, admin, now = Date.now()) {
  return !!(admin && d.last_error && !d.pending_fingerprint && d.next_poll_at * 1000 > now + 60_000);
}

export function retryPollTip(d, busy = false) {
  if (busy) return 'Retrying…';
  const next = shortTime(d.next_poll_at);
  return d.last_error === 'authentication_failed'
    ? `Retry poll now. Paused 24h after failed login; next auto retry ${next}`
    : `Retry poll now. ${d.last_error.replaceAll('_', ' ')} error; next auto retry ${next}`;
}

export async function retryPoll(api, d, refresh) {
  await api(`devices/${d.id}/retry-poll`, {});
  await refresh();
}
