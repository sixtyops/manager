const SENSITIVE_KEY_RE = /password|secret|token|credential|private|psk|community|auth_key|private_key/i;

export function redactConfig(val) {
  if (Array.isArray(val)) return val.map(redactConfig);
  if (val && typeof val === 'object') {
    const out = {};
    for (const [k, v] of Object.entries(val)) {
      out[k] = SENSITIVE_KEY_RE.test(k) ? 'Redacted' : redactConfig(v);
    }
    return out;
  }
  return val;
}

function redactDiffLine(line) {
  return String(line).replace(
    /("[A-Za-z0-9_-]*(?:password|secret|token|psk|community|auth_key|private_key|credential|private)[A-Za-z0-9_-]*"\s*[:=]\s*|(?:password|secret|token|psk|community|auth_key|private_key|credential|private)[A-Za-z0-9_-]*\s*[:=]\s*)("[^"]*"|'[^']*'|[^\s,;]+)/gi,
    '$1Redacted',
  );
}

export function redactDiffLines(lines) {
  return (lines || []).map(redactDiffLine);
}

export function shortHash(hash) {
  return typeof hash === 'string' ? hash.slice(0, 8) : '';
}

export function defaultComparePair(history) {
  if (!Array.isArray(history) || history.length < 2) {
    return { a: '', b: '' };
  }
  return { a: String(history[1].id), b: String(history[0].id) };
}

export function downloadUrl(ip, snapshotId = null) {
  const base = `/api/configs/${encodeURIComponent(ip)}/download`;
  if (snapshotId == null || snapshotId === '') return base;
  return `${base}?snapshot_id=${encodeURIComponent(snapshotId)}`;
}

export function fleetExportUrl() {
  return '/api/configs/export';
}
