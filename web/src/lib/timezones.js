export function scheduleZones(saved, intl = Intl) {
  let browser = '';
  try {
    browser = intl.DateTimeFormat().resolvedOptions().timeZone || '';
  } catch {
    // Keep manual selection available if the browser cannot resolve its zone.
  }
  const configured = saved && saved !== 'auto' ? saved : '';
  const choices = new Set([browser, 'UTC', ...(intl.supportedValuesOf?.('timeZone') ?? []), configured]);
  choices.delete('');
  return { browser, configured, selected: configured || browser, choices: [...choices] };
}
