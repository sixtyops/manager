export const NIGHTLY_CAP = 5;
export const MIN_LIMIT = 1;
export const MAX_LIMIT = 16;

export function validLimit(value) {
  return Number.isInteger(value) && value >= MIN_LIMIT && value <= MAX_LIMIT;
}

// The saved Linear limit, or undefined when the settings API does not offer it.
export function savedLimit(settings) {
  const value = settings?.firmware_linear_concurrency;
  return typeof value === 'string' && /^\d+$/.test(value) && validLimit(Number(value))
    ? Number(value)
    : undefined;
}

// The engine's report from GET /api/firmware/plan-preview, or null when absent or malformed.
export function engineLimit(plan) {
  const c = plan?.concurrency;
  return Number.isInteger(c?.requested) &&
    Number.isInteger(c?.effective) &&
    typeof c?.reason === 'string'
    ? c
    : null;
}

export function reasonText(reason) {
  return reason === 'canary'
    ? 'The first release runs one radio at a time until its canary and soak finish.'
    : reason
      ? 'Engine reason: ' + reason + '.'
      : '';
}
