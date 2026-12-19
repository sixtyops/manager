import { count } from './api.js';

export function fleetHealth(devices) {
  const cpes = devices.filter((d) => d.role === 'cpe');
  const infrastructure = devices.filter((d) => d.role !== 'cpe');
  const offline = infrastructure.filter((d) => d.status === 'offline');
  const roles = new Set(offline.map((d) => d.role));
  const label =
    roles.size === 1 ? { ap: 'AP', router: 'router', switch: 'switch' }[offline[0].role] : null;
  return {
    total: devices.length,
    offlineCpes: cpes.filter((d) => d.status === 'offline').length,
    offline: offline.length,
    outage:
      label === 'switch' && offline.length > 1
        ? offline.length + ' switches'
        : count(offline.length, label || 'infrastructure device'),
    pending: devices.some((d) => d.pending_fingerprint && (d.role !== 'cpe' || d.status !== 'offline')),
  };
}

export function hasHold(plan, rollouts) {
  return (
    plan?.rollout?.status === 'held' ||
    rollouts.some((r) => r.status === 'held' && r.held_reason !== 'cutoff')
  );
}

export function missingTarget(groups, count) {
  const missing = groups.filter((g) => !g.target_version);
  const first = missing[0];
  if (
    !first?.vendor ||
    !first.family ||
    missing.some((g) => g.vendor !== first.vendor || g.family !== first.family) ||
    missing.reduce((total, g) => total + g.device_count, 0) !== count
  )
    return { to: 'missing-targets', action: 'Review devices' };
  const label =
    first.model && missing.every((g) => g.model === first.model)
      ? first.model
      : first.family.toUpperCase();
  return { to: 'versions/' + first.vendor + '/' + first.family, action: 'Set target for ' + label };
}

export function nextAction(health, plan, rollouts, stopped, now) {
  if (stopped !== false)
    return {
      title: stopped ? 'Updates paused' : 'Checking Global Stop',
      action: stopped ? 'View progress' : null,
      to: 'progress',
    };
  const current = plan?.rollout;
  const running = rollouts.find((r) => r.status === 'running');
  if (running || current?.status === 'running')
    return {
      title: 'Rollout in progress',
      action: 'Monitor progress',
      to: 'progress',
    };
  if (hasHold(plan, rollouts))
    return {
      title: 'Rollout held',
      action: 'Inspect rollout',
      to: 'progress',
    };
  if (current?.armed)
    return {
      title: 'Updates armed',
      action: 'View next window',
      to: 'review',
    };
  if (rollouts.some((r) => r.status === 'queued' && r.id !== current?.id && r.cutoff_utc_ms > now))
    return {
      title: 'Rollout queued',
      action: 'Inspect rollout',
      to: 'progress',
    };
  if (health?.total === 0)
    return {
      title: 'Connect your first radio',
      action: 'Add radio',
      to: 'add',
    };
  if (health?.offline && inWindow(plan, now))
    return {
      title: health.outage + ' offline',
      action: 'Resolve connectivity',
      to: 'alerts',
    };
  if (health?.pending && plan?.window.enabled)
    return {
      title: 'Radio trust pending',
      action: 'Check radio trust',
      to: 'alerts',
    };
  if (!plan?.window.enabled) return null;
  const eligible = plan.groups.filter((g) => !g.blocked_reason).reduce((n, g) => n + g.device_count, 0);
  if (eligible) {
    const ready = current && plan.window.cutoff_utc_ms <= now + 86400000;
    return {
      title: count(eligible, 'eligible radio'),
      action: ready ? 'Review and arm' : 'Review updates',
      to: 'review',
    };
  }
  if (plan.groups.some((g) => !g.target_version))
    return {
      title: 'Firmware target missing',
      ...missingTarget(plan.groups, plan.fleet?.without_target),
    };
  if (plan.groups.length)
    return {
      title: 'Updates on hold',
      detail: plan.groups[0].blocked_reason,
      action: 'Review blocked updates',
      to: 'review',
    };
  return {
    title: 'No updates planned',
  };
}

export function hasActivity(hourly) {
  return hourly.some(([, updates, fixes, failures]) => updates || fixes || failures);
}

export function inWindow(plan, now) {
  const window = plan?.window;
  return !!window?.enabled && window.start_utc_ms <= now && now < window.window_end_utc_ms;
}

export function firmwareSummary(groups) {
  if (!groups) return 'Check firmware targets';
  if (!groups.length) return 'No updates planned';
  const eligible = groups.filter((g) => !g.blocked_reason).reduce((n, g) => n + g.device_count, 0);
  const blocked = groups.filter((g) => g.blocked_reason).reduce((n, g) => n + g.device_count, 0);
  return [eligible && count(eligible, 'eligible radio'), blocked && blocked + ' blocked']
    .filter(Boolean)
    .join(' · ');
}
