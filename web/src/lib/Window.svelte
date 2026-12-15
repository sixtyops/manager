<script>
  import { go, preview, saveSettings, count, clock } from './api';
  import { project } from './forecast';
  let { data, plan, paused, refresh, children } = $props();
  let win = $derived(plan?.window);
  let ramp = $derived(data.ramp_minutes);
  let pace = $state(null),
    dialog = $state(),
    pending = $state(false),
    error = $state('');
  let minutes = $derived(pace ?? ramp?.[0]);
  let scheduleButton = $state();
  let forecast = $derived(project(data, plan, minutes));
  let reserve = $derived(data.windows.find(([start]) => start === win.start_utc_ms)?.[1]);
  let cutoff = $derived(
    minutes === ramp[0] ? win.cutoff_utc_ms : Math.min(reserve, win.start_utc_ms + minutes * 60000),
  );
  let marker = $derived(
    (320 * (cutoff - win.start_utc_ms)) / (win.window_end_utc_ms - win.start_utc_ms),
  );
  const day = (ms) =>
    new Date(ms).toLocaleDateString('en-US', { month: 'short', day: 'numeric', timeZone: win.timezone });
  async function save() {
    if (pending) return;
    pending = true;
    error = '';
    try {
      const latest = await preview();
      if (!latest?.window.enabled || latest.rollout || latest.window.start_utc_ms !== win.start_utc_ms)
        throw Error('The plan changed. Reload the schedule.');
      await saveSettings(
        { firmware_window_ramp_minutes: JSON.stringify(ramp) },
        { firmware_window_ramp_minutes: [minutes, ...ramp.slice(1)] },
      );
      dialog.close();
      await refresh();
      pace = null;
      scheduleButton?.focus();
    } catch (e) {
      error = e.message;
    } finally {
      pending = false;
    }
  }
</script>

{#if !win?.enabled}
  <button class="window stack schedule-off" onclick={() => go('timing')}>
    <strong>{win ? 'Schedule off' : 'Check schedule'}</strong>
    <span class="window-link">Set maintenance window →</span>
  </button>
  {@render children([], false)}
{:else if !ramp?.length || !reserve}
  <p role="alert">The schedule changed. <button onclick={refresh}>Refresh schedule</button></p>
  {@render children([], false)}
{:else}
  <button bind:this={scheduleButton} class="window stack" onclick={() => go('timing')}>
    <span class="between">
      <b>
        {paused ? 'Paused' : win.start_utc_ms <= data.now_ms ? 'Window open' : 'Maintenance window'}
      </b><span>
        {day(win.start_utc_ms)} ›
      </span>
    </span>
    <strong>
      {clock(win.start_utc_ms, win.timezone)} → {clock(win.window_end_utc_ms, win.timezone)}
    </strong>
    <span class="between">
      <span>{win.timezone}</span><span>
        {pace !== null && pace !== ramp[0] ? 'Draft cutoff' : 'Cutoff'}
        {clock(cutoff, win.timezone)}
      </span>
    </span>
    <svg viewBox="0 0 320 24" preserveAspectRatio="none" aria-hidden="true">
      <rect y="6" width="320" height="9" rx="4" fill="var(--rail)" />
      <rect y="6" width={marker} height="9" rx="4" fill="var(--track)" />
      <path d="M{marker} 1v19" stroke="white" stroke-width="3" />
      {#each Array(31) as _, i}<path
          d="M{(i * 320) / 30} 18v{i % 5 ? 2 : 5}"
          stroke="white"
          opacity=".7"
        />{/each}
    </svg>
  </button>
  {@render children(paused ? [] : forecast.nights, minutes !== ramp[0])}
  <details class="surface pace">
    <summary class="between">
      <span>Update pace</span><span>{minutes} min <span aria-hidden="true">⌄</span></span>
    </summary>
    <div class="inset stack">
      <div class="between">
        <span>Estimated finish</span><b>
          {paused
            ? 'Paused'
            : !forecast.eligible
              ? 'No eligible updates'
              : forecast.finish
                ? day(forecast.finish)
                : 'Beyond forecast'}
        </b>
      </div>
      <small>
        {count(forecast.eligible, 'eligible device')}. Estimate uses {Math.ceil(
          data.seconds_per_update || 300,
        )} seconds per update, one device at a time, and this limit for each window. Each window needs approval.
      </small>
      <label class="between" for="pace">Pace · First window <b class="iris">{minutes} min</b></label>
      <input
        id="pace"
        type="range"
        min="30"
        max={ramp[1] ?? 120}
        step="1"
        value={minutes}
        disabled={!!plan.rollout || ramp[1] === 30}
        oninput={(e) => (pace = Number(e.currentTarget.value))}
      />
      {#if plan.rollout}<small>Review the existing plan before changing timing.</small>{/if}
      {#if minutes !== ramp[0]}<button class="action" onclick={() => dialog.showModal()}>
          Save pace
        </button>{/if}
    </div>
  </details>
  <dialog
    bind:this={dialog}
    aria-labelledby="save-pace"
    oncancel={(e) => {
      if (pending) e.preventDefault();
    }}
  >
    <div class="stack">
      <h2 id="save-pace">Save first window limit?</h2>
      <p>Change {ramp[0]} to {minutes} minutes. Later limits stay the same.</p>
      {#if error}<p role="alert">{error}</p>{/if}
      <div class="pair">
        <button disabled={pending} onclick={() => dialog.close()}>Cancel</button><button
          class="action"
          disabled={pending}
          onclick={save}
        >
          Save limit
        </button>
      </div>
    </div>
  </dialog>
{/if}
