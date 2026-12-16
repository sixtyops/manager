<script>
  import { go, clock } from './api';
  import { project } from './forecast';
  let { data, plan, paused, refresh, children } = $props();
  let win = $derived(plan?.window);
  let forecast = $derived(project(data, plan));
  let reserve = $derived(data.windows.find(([start]) => start === win.start_utc_ms)?.[1]);
  let marker = $derived(
    (320 * (win.cutoff_utc_ms - win.start_utc_ms)) / (win.window_end_utc_ms - win.start_utc_ms),
  );
  const day = (ms) =>
    new Date(ms).toLocaleDateString('en-US', { month: 'short', day: 'numeric', timeZone: win.timezone });
</script>

{#if !win?.enabled}
  <button class="window stack schedule-off" onclick={() => go('timing')}>
    <strong>{win ? 'Schedule off' : 'Check schedule'}</strong>
    <span class="window-link">Set maintenance window →</span>
  </button>
  {@render children([])}
{:else if !reserve}
  <p role="alert">The schedule changed. <button onclick={refresh}>Refresh schedule</button></p>
  {@render children([])}
{:else}
  <button class="window stack" onclick={() => go('timing')}>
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
        Last start before
        {clock(win.cutoff_utc_ms, win.timezone)}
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
  {@render children(paused ? [] : forecast.nights)}
{/if}
