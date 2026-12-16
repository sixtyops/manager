export function firmwareState(running, target) {
  if (!target) return 'No target';
  const parts = (value) => value?.replace(' rev ', '.').split('.');
  const current = parts(running);
  const desired = parts(target);
  if (
    !current ||
    current.length !== 4 ||
    desired.length !== 4 ||
    ![...current, ...desired].every((part) => /^(0|[1-9]\d*)$/.test(part) && Number(part) <= 4294967295)
  )
    return 'Unknown';
  const delta = current.map((part, i) => Number(part) - Number(desired[i])).find(Boolean);
  return !delta ? 'On target' : delta < 0 ? 'Out of date' : 'Above target';
}

export function deviceStatus(d) {
  if (d.pending_fingerprint) return { icon: 'untrusted', label: 'Untrusted' };
  if (d.status === 'offline') return { icon: 'offline', label: 'Disconnected' };
  if (d.last_error || d.snmp_location_mismatch) return { icon: 'warning', label: 'Needs attention' };
  if (d.status === 'online') return { icon: 'connected', label: 'Connected' };
  return { icon: 'unknown', label: 'Status unknown' };
}

export function fleetRows(site, families) {
  function row(d, parent) {
    const family = families?.find(
      (family) => family.vendor === d.vendor?.toLowerCase() && family.models.includes(d.model),
    );
    const target = family?.target?.version;
    const state = families ? firmwareState(d.firmware_version, target) : 'Target unavailable';
    const health = deviceStatus(d);
    const search = [
      site.name,
      d.ip,
      d.hostname,
      d.vendor,
      d.model,
      d.role,
      d.firmware_version,
      target,
      d.status,
      d.last_error?.replaceAll('_', ' '),
    ]
      .join(' ')
      .toLowerCase();
    return { d, parent, family, target, state, health, search };
  }
  return [
    ...site.routers.map((d) => row(d)),
    ...site.switches.map((d) => row(d)),
    ...site.aps.flatMap((ap) => [row(ap), ...ap.cpes.map((child) => row(child, ap))]),
    ...site.unlinked_cpes.map((d) => row(d)),
  ];
}

export function filterRows(rows, filter, term) {
  return rows.filter(({ d, health, state, search }) => {
    if (!search.includes(term) && !health.label.toLowerCase().startsWith(term)) return false;
    switch (filter) {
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
