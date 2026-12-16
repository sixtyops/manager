export function elapsed(start, end) {
  const ms = new Date(end).getTime() - Date.parse(start);
  if (!start || !end || !Number.isFinite(ms) || ms < 0) return '';
  const seconds = Math.floor(ms / 1000);
  if (seconds < 60) return seconds ? seconds + ' sec' : '<1 sec';
  const minutes = Math.floor(seconds / 60);
  return minutes < 60 ? minutes + ' min' : Math.floor(minutes / 60) + ' h ' + (minutes % 60) + ' min';
}

export function historyRow(r, now) {
  const cutoff =
    (r.status === 'held' && r.held_reason === 'cutoff') ||
    (r.scheduled && r.cutoff_utc_ms != null && r.status === 'queued' && now >= r.cutoff_utc_ms);
  const label = cutoff
    ? 'Window closed'
    : r.status === 'complete' && r.scheduled
      ? 'Window complete'
      : r.status;
  const end = r.status === 'running' ? now : r.updated_at;
  return {
    cutoff,
    label,
    duration: elapsed(r.first_attempt_at, end),
    family: r.family?.toUpperCase() || 'Multiple families',
    target: r.target_version || 'Mixed versions',
  };
}

export function memberResult(member, rollout) {
  if (member.status === 'succeeded') return 'Verified';
  if (member.status === 'in_flight') return 'In progress';
  if (member.status === 'failed') return 'Failed';
  if (
    member.status === 'held' ||
    (member.device_id === rollout.held_device_id &&
      rollout.status === 'held' &&
      rollout.held_reason !== 'cutoff')
  )
    return 'Held';
  return member.attempt_started_at ? 'Pending' : 'Not started';
}

export function holdReason(reason) {
  return (
    {
      stop: 'Global Stop',
      cutoff: 'Cutoff reached',
      ineligible: 'Device no longer eligible',
      unverified_attempt: 'Update could not be verified',
      failed: 'Update failed',
      version_mismatch: 'Version mismatch',
    }[reason] || reason?.replaceAll('_', ' ')
  );
}

export function outcomes(rollout) {
  const counts = new Map();
  for (const member of rollout.members) {
    const result = memberResult(member, rollout).toLowerCase();
    counts.set(result, (counts.get(result) || 0) + 1);
  }
  return [...counts].map(([label, total]) => total + ' ' + label).join(' · ');
}

export function targetGroups(rollout) {
  const groups = new Map();
  for (const member of rollout.members) {
    const { vendor, family, target_version: target } = member;
    const key = JSON.stringify([vendor, family, target]);
    if (!groups.has(key)) {
      groups.set(key, { key, vendor, family, target, members: [], verified: 0, failed: 0, held: 0 });
    }
    const group = groups.get(key);
    const result = memberResult(member, rollout);
    if (result === 'Verified') group.verified++;
    if (result === 'Failed') group.failed++;
    if (result === 'Held') group.held++;
    group.members.push(member);
  }
  const priority = (group) =>
    group.failed ? 0 : group.held ? 1 : group.verified < group.members.length ? 2 : 3;
  const affected = (member) =>
    member.device_id === rollout.held_device_id || ['held', 'failed'].includes(member.status);
  for (const group of groups.values()) {
    group.members.sort((a, b) => Number(affected(b)) - Number(affected(a)));
  }
  return [...groups.values()].sort((a, b) => priority(a) - priority(b));
}
