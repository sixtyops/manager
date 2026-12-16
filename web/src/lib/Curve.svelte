<script>
  import { api, preview, count } from './api';
  import { presets, project } from './forecast';
  import Load from './Load.svelte';
  let { preset = $bindable(), start, end } = $props();

  function bars(data, plan, choice, first, last) {
    const groups = plan?.groups.filter((g) => !g.blocked_reason) ?? [];
    const sample = !groups.length;
    const hours = first === '' || last === '' ? 0 : (Number(last) - Number(first) + 24) % 24;
    const span = hours ? (hours * 60 - 15) * 60000 : 0;
    const windowMs = sample && span ? 24 * 3600000 : span;
    const windows = Array.from({ length: 7 }, (_, i) => [i * 86400000, i * 86400000 + windowMs]);
    return {
      sample,
      ...project(
        { ...data, windows, now_ms: 0 },
        {
          window: { start_utc_ms: 0 },
          groups: sample ? [{ device_count: 200 }] : groups,
          curve: sample ? null : plan.curve,
        },
        choice,
      ),
    };
  }
</script>

<section class="card stack" aria-label="Rollout curve">
  <h2>Rollout curve</h2>
  <div class="curve-options">
    {#each Object.entries(presets) as [value, label]}
      <button type="button" aria-pressed={value === preset} onclick={() => (preset = value)}>
        {label}
      </button>
    {/each}
  </div>
  <small>
    {preset === 'exponential'
      ? 'Per release · 1 → 2 → 5 → 15 → 50 → remaining radios'
      : preset === 'linear'
        ? 'Up to 5 radios per night'
        : 'Lab or hotfix · All eligible radios, one at a time'}
  </small>
  <Load load={() => Promise.all([api('firmware/overview'), preview()])} label="nightly estimate">
    {#snippet children([data, plan])}
      {@const projection = bars(data, plan, preset, start, end)}
      {@const peak = Math.max(1, ...projection.nights.map((n) => n.count))}
      {#if projection.nights.length}
        <div class="between wrap">
          <b>Radios per night</b>
          <small>
            {projection.sample
              ? 'Example · ' + projection.eligible + ' radios'
              : count(projection.eligible, 'eligible radio')}
          </small>
        </div>
        <ol class="night-bars" aria-label="Estimated radios per night">
          {#each projection.nights as night, i}
            {@const h = Math.max(3, (night.count / peak) * 60)}
            <li>
              <b>{night.count}</b>
              <svg aria-hidden="true" viewBox="0 0 40 60" preserveAspectRatio="none">
                <rect x="0" y={60 - h} width="40" height={h} rx="2" fill="var(--iris)" />
              </svg>
              <small>Night {i + 1}</small>
            </li>
          {/each}
        </ol>
        <small>
          {projection.finish ? '' : 'First 7 nights · '}{projection.sample
            ? 'Example assumes enough time for each batch.'
            : 'Estimate for full windows.'} Arm each window separately.
        </small>
      {:else}<small>Choose a start and end time for the preview.</small>{/if}
      {#if plan?.rollout}<small>Existing rollouts keep their approved limits.</small>{/if}
    {/snippet}
  </Load>
</section>
