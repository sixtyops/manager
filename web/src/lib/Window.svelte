<script>
  import { go, preview, saveSettings, count } from './api';
  import { project } from './forecast';
  let { data, plan, stopped, refresh } = $props();
  let win = $derived(plan?.window);
  let ramp = $derived(data.ramp_minutes);
  let pace = $state(null),
    dialog = $state(),
    pending = $state(false),
    error = $state('');
  let minutes = $derived(pace ?? ramp?.[0]);
  let paused = $derived(stopped !== false || plan?.rollout?.status === 'held');
  let forecast = $derived(project(data, plan, minutes));
  let reserve = $derived(data.windows.find(([start]) => start === win.start_utc_ms)?.[1]);
  let cutoff = $derived(
    minutes === ramp[0] ? win.cutoff_utc_ms : Math.min(reserve, win.start_utc_ms + minutes * 60000),
  );
  let marker = $derived(
    (320 * (cutoff - win.start_utc_ms)) / (win.window_end_utc_ms - win.start_utc_ms),
  );
  const format = (ms, opts) => new Date(ms).toLocaleString('en-US', { ...opts, timeZone: win.timezone });
  const clock = (ms) => format(ms, { hour: '2-digit', minute: '2-digit', hourCycle: 'h23' });
  const day = (ms) => format(ms, { month: 'short', day: 'numeric' });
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
    } catch (e) {
      error = e.message;
    } finally {
      pending = false;
    }
  }
</script>

{#if !win?.enabled}
  <button class="window stack" onclick={() => go('timing')}>
    <span>Maintenance window</span><strong>{win ? 'Schedule off' : 'Check schedule'}</strong><span>
      Open timing →
    </span>
  </button>
{:else if !ramp?.length || !reserve}
  <p role="alert">The schedule changed. <button onclick={refresh}>Refresh schedule</button></p>
{:else}
  <button class="window stack" onclick={() => go('timing')}>
    <span class="between">
      <b>{paused ? 'Paused' : win.start_utc_ms <= data.now_ms ? 'Window open' : 'Next wave'}</b><span>
        {day(win.start_utc_ms)} ›
      </span>
    </span>
    <strong>{clock(win.start_utc_ms)} → {clock(win.window_end_utc_ms)}</strong>
    <span class="between">
      <span>{win.timezone}</span><span>
        {pace !== null && pace !== ramp[0] ? 'Draft cutoff' : 'Cutoff'}
        {clock(cutoff)}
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
    {#if !paused && forecast.eligible}<span class="between nights">
        <span>Updates/night</span>
        {#each forecast.nights as n}<span>{day(n.start)} <b>{n.count}</b></span>{/each}
      </span>{/if}
  </button>
  <section class="card stack">
    <details>
      <summary class="between">
        <span>Estimated finish</span><b>
          {paused
            ? 'Paused'
            : !forecast.eligible
              ? 'No eligible updates'
              : forecast.finish
                ? day(forecast.finish)
                : 'Beyond forecast'} ›
        </b>
      </summary>
      <p>
        {count(forecast.eligible, 'eligible device')}. Estimate uses {Math.ceil(
          data.seconds_per_update || 300,
        )} seconds per update, one device at a time, and this limit for each window. Each window needs approval.
      </p>
    </details>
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
  </section>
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
