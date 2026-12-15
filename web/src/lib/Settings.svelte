<script>
  import { untrack } from 'svelte';
  import { saveSettings } from './api';
  let { initial, route, refresh, admin } = $props();
  const days = ['mon', 'tue', 'wed', 'thu', 'fri', 'sat', 'sun'];
  const labels = {
    schedule_enabled: 'Schedule',
    schedule_days: 'Days',
    schedule_start_hour: 'Start hour',
    schedule_end_hour: 'End hour',
    timezone: 'Time zone',
    firmware_window_ramp_minutes: 'Window limits in minutes',
    firmware_canary_hold_days: 'Firmware Hold in days',
    firmware_update_cooldown_days: 'Cooldown in days',
    temperature_unit: 'Temperature unit',
  };
  const start = untrack(() => initial);
  const limits = JSON.parse(start.firmware_window_ramp_minutes);
  const baseline = {
    schedule_enabled: start.schedule_enabled === 'true',
    schedule_days:
      start.schedule_days
        ?.split(',')
        .map((day) => day.trim())
        .filter(Boolean) ?? [],
    schedule_start_hour: start.schedule_start_hour ?? '',
    schedule_end_hour: start.schedule_end_hour ?? '',
    timezone: start.timezone ?? '',
    firmware_window_ramp_minutes: limits,
    firmware_canary_hold_days: Number(start.firmware_canary_hold_days ?? 6),
    firmware_update_cooldown_days:
      start.firmware_update_cooldown_days == null
        ? undefined
        : Number(start.firmware_update_cooldown_days),
    temperature_unit: start.temperature_unit ?? 'auto',
  };
  let draft = $state(structuredClone(baseline)),
    dialog,
    pending = $state(false),
    error = $state('');
  let changes = $derived.by(() => {
    const result = {};
    for (const [key, value] of Object.entries(draft)) {
      if (JSON.stringify(value) !== JSON.stringify(baseline[key]))
        result[key] = Array.isArray(value) && key === 'schedule_days' ? value.join(',') : value;
    }
    return result;
  });
  let valid = $derived(
    route !== 'timing' ||
      !draft.schedule_enabled ||
      (draft.schedule_days.length &&
        draft.timezone.trim() &&
        draft.timezone !== 'auto' &&
        draft.schedule_start_hour !== draft.schedule_end_hour &&
        draft.schedule_start_hour !== '' &&
        draft.schedule_end_hour !== ''),
  );
  async function save() {
    if (pending) return;
    pending = true;
    try {
      await saveSettings(initial, changes);
      dialog.close();
      refresh();
    } catch (e) {
      error = e.message;
    } finally {
      pending = false;
    }
  }
</script>

<form
  class="stack"
  onsubmit={(e) => {
    e.preventDefault();
    error = '';
    dialog.showModal();
  }}
>
  <fieldset disabled={!admin || pending} class="stack">
    {#if route === 'timing'}
      <section class="card stack">
        <label class="between">
          Maintenance window<input type="checkbox" bind:checked={draft.schedule_enabled} />
        </label>
        <div class="pair">
          {#each ['schedule_start_hour', 'schedule_end_hour'] as key}
            <label>
              {key === 'schedule_start_hour' ? 'Start' : 'End'}
              <select bind:value={draft[key]} required={draft.schedule_enabled}>
                <option disabled value="">Select hour</option>
                {#each Array(24) as _, hour}<option value={String(hour)}>
                    {String(hour).padStart(2, '0')}:00
                  </option>{/each}
              </select>
            </label>
          {/each}
        </div>
        <div class="week">
          {#each days as day}
            <button
              type="button"
              aria-pressed={draft.schedule_days.includes(day)}
              onclick={() =>
                (draft.schedule_days = days.filter((d) =>
                  d === day ? !draft.schedule_days.includes(d) : draft.schedule_days.includes(d),
                ))}
            >
              {day[0].toUpperCase() + day.slice(1)}
            </button>
          {/each}
        </div>
        <label>
          Time zone<input
            bind:value={draft.timezone}
            placeholder={Intl.DateTimeFormat().resolvedOptions().timeZone}
            required={draft.schedule_enabled}
          />
        </label>
        <button
          type="button"
          onclick={() => (draft.timezone = Intl.DateTimeFormat().resolvedOptions().timeZone)}
        >
          Use browser time zone
        </button>
        {#if !valid}<p role="status">
            Choose different start and end hours, a time zone and at least one day.
          </p>{/if}
      </section>
      <section class="card stack">
        <h2>New firmware</h2>
        {#each draft.firmware_window_ramp_minutes as limit, i}
          <label>
            Window {i + 1} limit (minutes)
            <input
              type="number"
              required
              min={draft.firmware_window_ramp_minutes[i - 1] ?? 30}
              max={draft.firmware_window_ramp_minutes[i + 1] ?? 120}
              bind:value={draft.firmware_window_ramp_minutes[i]}
            />
          </label>
        {/each}
        <small>Cutoff stops new starts. Active recovery can finish.</small>
      </section>
    {:else if route === 'rules'}
      <section class="card stack">
        <label>
          Firmware Hold (days)<input
            required
            type="number"
            min="6"
            max="365"
            bind:value={draft.firmware_canary_hold_days}
          />
        </label>
        <label>
          Update cooldown (days)<input
            type="number"
            min="0"
            max="365"
            placeholder="Not configured"
            required={baseline.firmware_update_cooldown_days !== undefined}
            bind:value={draft.firmware_update_cooldown_days}
          />
        </label>
        <p>
          Weather Guard · {initial.weather_check_enabled === 'true'
            ? 'Enabled'
            : initial.weather_check_enabled === 'false'
              ? 'Disabled'
              : 'Default'}
        </p>
        <p>
          One device at a time. Update CPEs before APs, then switches. The first failure stops the queue.
        </p>
      </section>
    {:else}
      <section class="card stack">
        <label>
          Temperature unit<select bind:value={draft.temperature_unit}>
            <option value="auto">Automatic</option><option value="c">Celsius</option><option value="f">
              Fahrenheit
            </option>
          </select>
        </label>
        <p>Require hardware key · {initial['arming.require_hardware_key'] === 'false' ? 'Off' : 'On'}</p>
      </section>
    {/if}
  </fieldset>
  {#if admin}<button class="action" disabled={!Object.keys(changes).length || !valid || pending}>
      Review changes
    </button>{:else}<p>Only administrators can change these settings.</p>{/if}
  <a href="/#settings">All settings and key policy in current console →</a>
</form>
<dialog
  bind:this={dialog}
  aria-labelledby="changes-title"
  oncancel={(e) => {
    if (pending) e.preventDefault();
  }}
>
  <div class="stack">
    <h2 id="changes-title">Save changes?</h2>
    {#each Object.entries(changes) as [key, value]}<p>
        {labels[key]} · {String(value) || 'None'}
      </p>{/each}
    {#if error}<p role="alert">{error}</p>{/if}
    <div class="pair">
      <button disabled={pending} onclick={() => dialog.close()}>Cancel</button><button
        class="action"
        disabled={pending}
        onclick={save}
      >
        Save changes
      </button>
    </div>
  </div>
</dialog>
