<script>
  import Curve from './Curve.svelte';
  import Concurrency from './Concurrency.svelte';
  import { savedLimit, validLimit } from './concurrency';
  import { presets } from './forecast';
  import Policy from './Policy.svelte';
  import { untrack } from 'svelte';
  import Load from './Load.svelte';
  import { api, saveSettings, scheduleHour } from './api';
  import { scheduleZones } from './timezones';
  let { initial, route, refresh, admin } = $props();
  const days = ['mon', 'tue', 'wed', 'thu', 'fri', 'sat', 'sun'];
  const windowFields = ['schedule_days', 'schedule_start_hour', 'schedule_end_hour'];
  const scheduleFields = ['schedule_enabled', 'timezone', ...windowFields];
  const labels = {
    firmware_rollout_curve: 'Rollout curve',
    firmware_linear_concurrency: 'Linear concurrency limit',
    firmware_canary_hold_days: 'Firmware Hold in days',
    firmware_update_cooldown_days: 'Cooldown in days',
    temperature_unit: 'Temperature unit',
    poller_concurrency: 'Concurrent polls',
    slack_webhook_url: 'Slack webhook',
    zip_code: 'Weather ZIP code',
    min_temperature_c: 'Minimum temperature (°C)',
    weather_check_enabled: 'Weather checks',
    firmware_beta_enabled: 'Beta firmware',
    autoupdate_enabled: 'Automatic updates',
    schedule_scope: 'Saved scope',
    schedule_scope_data: 'Scope selection',
    bank_mode: 'Bank preference',
    allow_downgrade: 'Downgrade preference',
  };
  const start = untrack(() => initial);
  const zones = untrack(() => (route === 'timing' ? scheduleZones(start.timezone) : null));
  const baseline = {
    schedule_enabled: start.schedule_enabled === 'true',
    schedule_days:
      start.schedule_days
        ?.split(',')
        .map((day) => day.trim())
        .filter(Boolean) ?? [],
    schedule_start_hour: start.schedule_start_hour ?? '',
    schedule_end_hour: start.schedule_end_hour ?? '',
    timezone: zones?.selected ?? start.timezone ?? '',
    firmware_rollout_curve: start.firmware_rollout_curve,
    firmware_linear_concurrency: savedLimit(start),
    firmware_canary_hold_days: Number(start.firmware_canary_hold_days ?? 6),
    firmware_update_cooldown_days:
      start.firmware_update_cooldown_days == null
        ? undefined
        : Number(start.firmware_update_cooldown_days),
    poller_concurrency: Number(start.poller_concurrency),
    zip_code: start.zip_code || '',
    min_temperature_c: start.min_temperature_c == null ? undefined : Number(start.min_temperature_c),
    weather_check_enabled: start.weather_check_enabled === 'true',
    firmware_beta_enabled: start.firmware_beta_enabled === 'true',
    autoupdate_enabled: start.autoupdate_enabled === 'true',
    schedule_scope: start.schedule_scope ?? 'all',
    schedule_scope_data: (start.schedule_scope_data || '')
      .split(',')
      .map((s) => s.trim())
      .filter(Boolean),
    bank_mode: start.bank_mode || 'one',
    allow_downgrade: start.allow_downgrade === 'true',
    temperature_unit: start.temperature_unit ?? 'auto',
  };
  let draft = $state(structuredClone(baseline)),
    dialog,
    pending = $state(false),
    error = $state('');
  let webhook = $state(''),
    clearWebhook = $state(false);
  let limitShown = $derived(
    admin &&
      route === 'timing' &&
      baseline.firmware_linear_concurrency !== undefined &&
      draft.firmware_rollout_curve === 'linear',
  );
  let changes = $derived.by(() => {
    const result = {};
    for (const [key, value] of Object.entries(draft)) {
      if (key === 'firmware_linear_concurrency' && !limitShown) continue;
      if (JSON.stringify(value) !== JSON.stringify(baseline[key]))
        result[key] =
          Array.isArray(value) && ['schedule_days', 'schedule_scope_data'].includes(key)
            ? value.join(',')
            : key === 'firmware_linear_concurrency'
              ? String(value)
              : value;
    }
    if (
      zones &&
      !zones.configured &&
      draft.timezone &&
      (draft.schedule_enabled || windowFields.some((key) => Object.hasOwn(result, key)))
    ) {
      result.timezone = draft.timezone;
    }
    if (clearWebhook) result.slack_webhook_url = '';
    else if (webhook.trim()) result.slack_webhook_url = webhook.trim();
    return result;
  });
  let reviewSchedule = $derived(zones && scheduleFields.some((key) => Object.hasOwn(changes, key)));
  let valid = $derived(
    (!limitShown || validLimit(draft.firmware_linear_concurrency)) &&
      (route === 'settings'
        ? draft.schedule_scope === 'all' || draft.schedule_scope_data.length > 0
        : route !== 'timing' ||
          !draft.schedule_enabled ||
          (draft.schedule_days.length &&
            draft.timezone.trim() &&
            draft.timezone !== 'auto' &&
            draft.schedule_start_hour !== draft.schedule_end_hour &&
            draft.schedule_start_hour !== '' &&
            draft.schedule_end_hour !== '')),
  );
  async function save() {
    if (pending) return;
    pending = true;
    try {
      await saveSettings(initial, changes, reviewSchedule ? scheduleFields : []);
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
        <button
          type="button"
          class="row schedule-switch"
          role="switch"
          aria-checked={draft.schedule_enabled}
          aria-describedby="schedule-help"
          onclick={() => (draft.schedule_enabled = !draft.schedule_enabled)}
        >
          <span class="toggle" aria-hidden="true"></span>
          <span>Scheduled firmware updates</span>
          <span aria-hidden="true">{draft.schedule_enabled ? 'On' : 'Off'}</span>
        </button>
        <small id="schedule-help">
          New starts stop 15 minutes before End. Active recovery can finish.
        </small>
        <div class="pair">
          {#each ['schedule_start_hour', 'schedule_end_hour'] as key}
            <label>
              {key === 'schedule_start_hour' ? 'Start' : 'End'}
              <select bind:value={draft[key]} required={draft.schedule_enabled}>
                <option disabled value="">Select hour</option>
                {#each Array(24) as _, hour}<option value={String(hour)}>
                    {scheduleHour(hour)}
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
          Time zone
          <select bind:value={draft.timezone} required={draft.schedule_enabled}>
            {#if !zones.selected}<option disabled value="">Choose a time zone</option>{/if}
            {#each zones.choices as zone}
              <option value={zone}>{zone}{zone === zones.browser ? ' (this browser)' : ''}</option>
            {/each}
          </select>
        </label>
        {#if !zones.configured && zones.browser && draft.timezone === zones.browser}
          <small> Manager keeps this time zone when you travel. </small>
        {/if}
        {#if !valid}<p role="status">
            {#if !draft.timezone}Choose a time zone.{/if}
            {#if !draft.schedule_days.length}Select at least one day.{/if}
            {#if !draft.schedule_start_hour || !draft.schedule_end_hour || draft.schedule_start_hour === draft.schedule_end_hour}
              Choose different start and end hours.
            {/if}
          </p>{/if}
      </section>
      {#if admin}
        <Curve
          bind:preset={draft.firmware_rollout_curve}
          start={draft.schedule_start_hour}
          end={draft.schedule_end_hour}
        />
        <Concurrency
          curve={draft.firmware_rollout_curve}
          savedCurve={baseline.firmware_rollout_curve}
          saved={baseline.firmware_linear_concurrency}
          bind:value={draft.firmware_linear_concurrency}
        />
      {/if}
      <section class="card stack">
        <h2>Safeguards</h2>
        <div class="pair">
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
        </div>
        <p>Scheduled updates use one bank. Confirm each downgrade on Versions.</p>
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
        <label>
          Concurrent polls<input
            type="number"
            required
            min="4"
            max="128"
            bind:value={draft.poller_concurrency}
          />
        </label>
      </section>
      {#if admin}
        <section class="card stack">
          <h2>Notifications</h2>
          <p>Slack webhook · {initial.slack_webhook_url ? 'Configured' : 'Not configured'}</p>
          <label>
            New Slack webhook URL<input
              type="password"
              autocomplete="new-password"
              disabled={clearWebhook}
              bind:value={webhook}
            />
          </label>
          {#if initial.slack_webhook_url}<label class="between">
              Remove webhook<input type="checkbox" bind:checked={clearWebhook} />
            </label>{/if}
        </section>
        <details class="card">
          <summary>Saved preferences</summary>
          <div class="stack">
            <p>
              Manager stores these preferences. They do not control the rollout engine. Review each plan
              before arming.
            </p>
            <label>
              Saved schedule scope<select
                bind:value={draft.schedule_scope}
                onchange={() => (draft.schedule_scope_data = [])}
              >
                <option value="all">All radios</option>
                <option value="sites">Selected sites</option>
                <option value="aps">Selected APs</option>
              </select>
            </label>
            {#if draft.schedule_scope !== 'all'}
              <Load load={() => api('topology')} label="scope choices">
                {#snippet children(topology)}
                  {@const choices =
                    draft.schedule_scope === 'sites'
                      ? topology.sites.map((s) => [String(s.id), s.name])
                      : topology.sites.flatMap((s) => s.aps.map((d) => [d.ip, s.name + ' · ' + d.ip]))}
                  {#each choices as [id, label]}
                    <label class="between">
                      {label}<input type="checkbox" value={id} bind:group={draft.schedule_scope_data} />
                    </label>
                  {:else}<p>No matching sites or APs yet.</p>{/each}
                {/snippet}
              </Load>
            {/if}
            <label>
              Bank preference<select bind:value={draft.bank_mode}>
                <option value="one">One bank</option><option value="both">Both banks</option>
              </select>
            </label>
            <label class="between">
              Allow downgrade preference<input type="checkbox" bind:checked={draft.allow_downgrade} />
            </label>
            <small>Scheduled updates use one bank. Confirm individual downgrades on Versions.</small>
            <label class="between">
              Weather checks<input type="checkbox" bind:checked={draft.weather_check_enabled} />
            </label>
            <label>Weather ZIP code<input bind:value={draft.zip_code} /></label>
            <label>
              Minimum temperature (°C)<input
                type="number"
                step="any"
                min="-100"
                max="100"
                required={baseline.min_temperature_c !== undefined}
                bind:value={draft.min_temperature_c}
              />
            </label>
            <label class="between">
              Beta firmware<input type="checkbox" bind:checked={draft.firmware_beta_enabled} />
            </label>
            <label class="between">
              Automatic updates<input type="checkbox" bind:checked={draft.autoupdate_enabled} />
            </label>
          </div>
        </details>
      {/if}
    {/if}
  </fieldset>
  {#if admin}<button class="action" disabled={!Object.keys(changes).length || !valid || pending}>
      Review changes
    </button>{:else}<p>Only administrators can change these settings.</p>{/if}
</form>
{#if admin && route === 'settings'}<Policy
    required={initial['arming.require_hardware_key'] !== 'false'}
    {refresh}
  />{/if}
<dialog
  bind:this={dialog}
  aria-labelledby="changes-title"
  oncancel={(e) => {
    if (pending) e.preventDefault();
  }}
>
  <div class="stack">
    <h2 id="changes-title">Save changes?</h2>
    {#if reviewSchedule}
      <p>Scheduled firmware updates · {draft.schedule_enabled ? 'On' : 'Off'}</p>
      {#if draft.schedule_days.length}<p>
          {draft.schedule_days.map((day) => day[0].toUpperCase() + day.slice(1)).join(', ')}
        </p>{/if}
      {#if draft.schedule_start_hour && draft.schedule_end_hour}
        <p>
          {scheduleHour(draft.schedule_start_hour)} – {scheduleHour(draft.schedule_end_hour)}
        </p>
      {/if}
      {#if draft.timezone}<p>Time zone · {draft.timezone}</p>{/if}
    {/if}
    {#each Object.entries(changes).filter(([key]) => !scheduleFields.includes(key)) as [key, value]}<p>
        {labels[key]} · {key === 'firmware_rollout_curve'
          ? presets[value]
          : key === 'slack_webhook_url'
            ? clearWebhook
              ? 'Remove'
              : 'Replace'
            : String(value) || 'None'}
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
