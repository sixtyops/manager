export const presets = {
  exponential: 'Exponential',
  linear: 'Linear',
  all: 'All in window',
};

export function project(data, plan, preset = plan.curve?.preset ?? 'exponential') {
  const duration = Math.ceil(data.seconds_per_update || 300) * 1000;
  const eligible = plan.groups.filter((g) => !g.blocked_reason).reduce((n, g) => n + g.device_count, 0);
  const stages = [...(plan.curve?.stages ?? [0])];
  const nights = [];
  let updated = 0;
  for (const [start, reserve] of data.windows) {
    if (start < plan.window.start_utc_ms || updated === eligible) continue;
    const begin = Math.max(start, data.now_ms);
    const capacity = Math.ceil((reserve - begin) / duration);
    if (capacity <= 0) continue;
    const used = new Map();
    let count = 0;
    while (updated < eligible && count < capacity) {
      const release = plan.curve?.order[updated] ?? 0;
      const taken = used.get(release) ?? 0;
      if (preset === 'exponential' && taken >= ([1, 2, 5, 15, 50][stages[release]] ?? Infinity)) break;
      if (preset === 'linear' && count >= 5) break;
      used.set(release, taken + 1);
      count++;
      updated++;
    }
    for (const id of used.keys()) stages[id]++;
    nights.push({ start, count });
    if (updated === eligible) return { nights, eligible, finish: begin + count * duration };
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

export function coverage(fleet, nights) {
  let current = fleet.on_target;
  const point = (start) => ({
    start,
    count: current,
    percent: (100 * current) / fleet.total,
  });
  const points = [point(null)];
  for (const night of nights) {
    current += night.count;
    points.push(point(night.start));
  }
  return points;
}

export function percent(value) {
  if (value > 0 && value < 1) return '<1%';
  if (value > 99 && value < 100) return '>99%';
  return Math.round(value) + '%';
}
