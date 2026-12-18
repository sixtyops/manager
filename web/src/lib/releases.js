export function choices(family) {
  const byVersion = new Map();
  for (const image of family.releases) {
    if (!byVersion.get(image.version)?.downloaded) byVersion.set(image.version, image);
  }
  const latest = byVersion.get(family.latest_stable?.version);
  const target = family.target;
  const confirmed = (image) =>
    target?.pinned &&
    target.version === image.version &&
    target.sha256 === image.sha256 &&
    (!image.requires_downgrade || target.downgrade_confirmed);
  const actions = [];
  if (latest?.requires_downgrade) {
    if (!confirmed(latest)) actions.push({ ...latest, stable: true });
  } else if (latest?.downloaded) actions.push({ ...latest, follow: true, current: !target?.pinned });
  // A pinned image that is not verified yet shows its download state.
  const pending = ['downloading', 'verify_failed'].includes(target?.verification_state) ? target : null;
  for (const image of byVersion.values()) {
    if (image === latest && latest.requires_downgrade) continue;
    const state = image.version === pending?.version && { pending: pending.verification_state };
    actions.push({ ...image, current: !!confirmed(image), ...state });
  }
  return actions;
}

export function verifying(catalog) {
  return catalog.families.some((f) => f.target?.verification_state === 'downloading');
}

export function metadata(filename, families, devices) {
  const match = /^([\w-]+?)-v?(\d+\.\d+\.\d+)-r(\d+)(?:-.*)?\.bin$/.exec(filename);
  if (!match) return null;
  const family = families.find((f) => f.family === match[1]);
  if (!family) return null;
  const target = match[2] + '.' + match[3];
  const groups = new Map();
  for (const d of devices) {
    if (d.vendor?.toLowerCase() !== family.vendor || !family.models.includes(d.model)) continue;
    const running = d.firmware_version?.replace(' rev ', '.');
    if (!/^\d+\.\d+\.\d+\.\d+$/.test(running) || running === target) continue;
    const key = d.model + ' ' + running;
    const prior = running.split('.').map(Number);
    const delta = target
      .split('.')
      .map((x, i) => Number(x) - prior[i])
      .find((n) => n !== 0);
    if (!groups.has(key))
      groups.set(key, {
        model: d.model,
        running_version: running,
        target_version: target,
        vendor: family.vendor,
        allow_downgrade: delta < 0,
        devices: [],
      });
    groups.get(key).devices.push(d);
  }
  return { target, family: family.label, groups: [...groups.values()] };
}

export function grantFor(grants, plan, kind = 'firmware_rollout') {
  return grants.find(
    (g) =>
      g.window_key === plan.window_key &&
      g.plan_digest === plan.plan_digest &&
      (!g.job_kind ||
        (g.job_kind === kind &&
          g.job_id === (plan.job_id && kind === 'config_job' ? plan.job_id : plan.id) &&
          plan.status !== 'queued')),
  );
}
