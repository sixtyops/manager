export function project(data, plan, pace) {
  const duration = Math.ceil(data.seconds_per_update || 300) * 1000;
  const eligible = plan.groups.filter((g) => !g.blocked_reason).reduce((n, g) => n + g.device_count, 0);
  let remaining = eligible;
  const nights = [];
  for (const [start, reserve] of data.windows) {
    if (start < plan.window.start_utc_ms || !remaining) continue;
    const begin = Math.max(start, data.now_ms);
    const cutoff = Math.min(reserve, start + pace * 60000);
    const capacity = Math.ceil((cutoff - begin) / duration);
    if (capacity <= 0) continue;
    const count = Math.min(remaining, capacity);
    if (nights.length < 3) nights.push({ start, count });
    remaining -= count;
    if (!remaining) return { nights, eligible, finish: begin + count * duration };
  }
  return { nights, eligible, finish: null };
}

export function series(data, days, column, prior = false) {
  const end = new Date(data.now_ms);
  if (prior) {
    const month = end.getUTCMonth();
    end.setUTCFullYear(end.getUTCFullYear() - 1);
    if (end.getUTCMonth() !== month) end.setUTCDate(0);
  }
  const step = days === 1 ? 3600000 : 86400000;
  const length = days === 1 ? 24 : days;
  const start = (Math.floor(end / step) - length + 1) * step;
  const values = Array(length).fill(0);
  for (const row of data.hourly) {
    const at = row[0] * 1000;
    if (at >= start && at <= end) values[Math.floor((at - start) / step)] += row[column];
  }
  return { start, step, values, total: values.reduce((n, value) => n + value, 0) };
}
