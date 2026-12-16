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
