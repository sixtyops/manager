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
