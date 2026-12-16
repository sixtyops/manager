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

export function fleetRows(site, families) {
  function row(d, parent) {
    const target = families?.find(
      (family) => family.vendor === d.vendor?.toLowerCase() && family.models.includes(d.model),
    )?.target?.version;
    const state = families ? firmwareState(d.firmware_version, target) : 'Target unavailable';
    const attention = !!(
      d.pending_fingerprint ||
      d.status !== 'online' ||
      d.last_error ||
      d.snmp_location_mismatch
    );
    const search = [
      site.name,
      d.ip,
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
    return { d, parent, target, state, attention, search };
  }
  return [
    ...site.routers.map((d) => row(d)),
    ...site.switches.map((d) => row(d)),
    ...site.aps.flatMap((ap) => [row(ap), ...ap.cpes.map((child) => row(child, ap))]),
    ...site.unlinked_cpes.map((d) => row(d)),
  ];
}

export function filterRows(rows, filter, term) {
  return rows.filter(({ d, attention, state, search }) => {
    if (!search.includes(term)) return false;
    switch (filter) {
      case 'Needs attention':
        return attention;
      case 'Needs trust':
        return !!d.pending_fingerprint;
      case 'Offline':
        return d.status === 'offline';
      case 'Offline CPEs':
        return d.role === 'cpe' && d.status === 'offline';
      case 'Out of date':
        return state === filter;
      default:
        return true;
    }
  });
}
