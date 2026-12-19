import { clock } from './api.js';

export function startLabel(win, now) {
  const start = win.start_utc_ms;
  if (!Number.isFinite(start) || !Number.isFinite(now)) return 'check start time';
  if (now >= win.cutoff_utc_ms) return 'window closed';
  if (now >= start) return 'starts now';
  const timeZone = win.timezone || win.window_key?.split('@')[1] || 'UTC';
  const local = new Intl.DateTimeFormat('en-CA', {
    year: 'numeric',
    month: '2-digit',
    day: '2-digit',
    timeZone,
  });
  const day = (ms) => {
    const fields = Object.fromEntries(local.formatToParts(ms).map(({ type, value }) => [type, value]));
    return Date.UTC(+fields.year, +fields.month - 1, +fields.day);
  };
  const difference = (day(start) - day(now)) / 86400000;
  const date =
    difference === 0
      ? 'today'
      : difference === 1
        ? 'tomorrow'
        : new Date(start).toLocaleDateString('en-US', { month: 'short', day: 'numeric', timeZone });
  return 'starts ' + date + ' ' + clock(start, timeZone);
}

export function windowState({ work, window, now_ms: now }) {
  const schedule = work?.start_utc_ms != null ? work : window;
  if (!schedule) return 'unknown';
  if (schedule.enabled === false) return 'off';
  return schedule.start_utc_ms <= now && now < schedule.cutoff_utc_ms ? 'open' : 'closed';
}

export function remaining({ counts, seconds_per_update, radios }) {
  const seconds = seconds_per_update || 300;
  const wave = Math.max(0, ...radios.map((r) => seconds - (r.elapsed_seconds ?? 0)));
  return Math.max(1, Math.ceil((wave + counts.queued * seconds) / 60));
}

export async function weatherStatus(load) {
  try {
    const weather = await load('weather/status');
    return weather.status || 'unknown';
  } catch (error) {
    return error.status === 404 ? null : 'unavailable';
  }
}
