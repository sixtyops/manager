export async function api(path, body, method = body ? 'POST' : 'GET', headers = {}) {
  const multipart = body instanceof FormData;
  const response = await fetch('/api/' + path, {
    method,
    credentials: 'same-origin',
    cache: 'no-store',
    headers: body && !multipart ? { 'Content-Type': 'application/json', ...headers } : headers,
    body: multipart ? body : body ? JSON.stringify(body) : undefined,
  });
  if (response.status === 401) {
    location.assign('/login');
    throw Error('Sign in again.');
  }
  if (!response.ok) {
    const error = await response.json().catch(() => ({}));
    throw Object.assign(Error(error.detail || 'Request failed (' + response.status + ').'), {
      status: response.status,
      code: error.code,
    });
  }
  const text = await response.text();
  return text ? JSON.parse(text) : null;
}

export const tabs = {
  overview: 'Overview',
  fleet: 'Fleet',
  versions: 'Firmware',
  config: 'Config',
  more: 'More',
};
export const firmware = {
  versions: 'Versions',
  timing: 'Options',
  progress: 'Progress',
};
const tools = {
  users: 'Users',
  keys: 'Arming keys',
  audit: 'Activity history',
  settings: 'System settings',
  backups: 'Configuration backups',
};
export const titles = {
  ...tabs,
  ...firmware,
  ...tools,
  review: 'Plan review',
  alerts: 'Fleet alerts',
  'missing-targets': 'Devices without a firmware target',
  'offline-cpes': 'Offline CPEs',
  drift: 'Config drift',
};
export function currentRoute(hash) {
  if (/^#progress\/[1-9]\d*$/.test(hash)) return 'progress';
  if (hash === '#rules') return 'timing';
  if (/^#versions\/[\w-]+\/[\w-]+$/.test(hash)) return 'versions';
  const name = hash.slice(1);
  return Object.hasOwn(titles, name) ? name : 'overview';
}
export function section(route) {
  if (Object.hasOwn(firmware, route) || route === 'review') return 'versions';
  if (Object.hasOwn(tools, route)) return 'more';
  if (route === 'drift') return 'config';
  if (route === 'missing-targets' || route === 'alerts' || route === 'offline-cpes') return 'fleet';
  return route;
}
export const go = (route) => {
  location.hash = route;
};
export function clock(value, timeZone) {
  return new Date(value).toLocaleTimeString('en-US', {
    timeZone,
    hour: 'numeric',
    minute: '2-digit',
    hour12: true,
  });
}

export function scheduleHour(hour) {
  return clock(Date.UTC(2000, 0, 1, Number(hour)), 'UTC');
}

export function time(value) {
  if (!value) return 'Unknown';
  const date = new Date(typeof value === 'number' && value < 1e12 ? value * 1000 : value);
  return Number.isNaN(date.getTime())
    ? 'Unknown'
    : date.toLocaleString('en-US', { dateStyle: 'medium', timeStyle: 'short', hour12: true });
}
export function shortTime(value) {
  if (!value) return 'Unknown';
  const date = new Date(typeof value === 'number' && value < 1e12 ? value * 1000 : value);
  if (Number.isNaN(date.getTime())) return 'Unknown';
  const options = { month: 'short', day: 'numeric', hour: 'numeric', minute: '2-digit' };
  if (date.getFullYear() !== new Date().getFullYear()) options.year = 'numeric';
  return date.toLocaleString('en-US', options);
}
export function display(value) {
  if (value == null) return 'Unknown';
  if (typeof value !== 'object') return String(value);
  if (value.redacted || value.secret) return 'Hidden';
  if (Array.isArray(value)) return value.map(display).join(', ');
  return Object.entries(value)
    .map(([key, v]) => key + ' ' + display(v))
    .join(' · ');
}
export function flatten(site) {
  return [
    ...site.aps.flatMap((ap) => [ap, ...ap.cpes]),
    ...site.routers,
    ...site.switches,
    ...site.unlinked_cpes,
  ];
}
export async function preview() {
  try {
    return await api('firmware/plan-preview');
  } catch (e) {
    if (e.status === 409) return null;
    throw e;
  }
}
export async function saveSettings(initial, changes, reviewedFields = []) {
  const { settings } = await api('settings');
  for (const key of new Set([...Object.keys(changes), ...reviewedFields])) {
    if (settings[key] !== initial[key]) throw Error('Settings changed. Reload this page before saving.');
  }
  await api('settings', changes, 'PUT');
}

export function count(n, noun) {
  return n + ' ' + noun + (n === 1 ? '' : 's');
}

export const VENDOR_LABEL = {
  tachyon: 'Tachyon',
  ubiquiti: 'Ubiquiti',
  cambium: 'Cambium',
  mikrotik: 'MikroTik',
};

export function radioUrl(ip, http = false) {
  if (typeof ip !== 'string' || !/^[\da-f.:]+$/i.test(ip)) return null;
  const v6 = ip.includes(':');
  if (!v6 && !/^\d+\.\d+\.\d+\.\d+$/.test(ip)) return null;
  try {
    const url = new URL((http ? 'http://' : 'https://') + (v6 ? '[' + ip + ']' : ip));
    return v6 || url.hostname === ip ? url.href : null;
  } catch {
    return null;
  }
}
