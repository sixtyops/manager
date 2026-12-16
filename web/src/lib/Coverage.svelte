<script>
  import { count, go } from './api';
  import { missingTarget } from './overview';
  import { coverage, percent } from './forecast';
  let { fleet, groups, nights, draft, timezone } = $props();
  let points = $derived(coverage(fleet, nights));
  let last = $derived(points.length - 1);
  const target = $derived(missingTarget(groups, fleet.without_target));
  const pageSize = 6;
  let selected = $state(0);
  let pages = $derived(Math.ceil(last / pageSize));
  let page = $derived(Math.min(selected, pages - 1));
  let offset = $derived(page * pageSize);
  let width = $state(320);
  let ticks = $derived(Math.min(last, Math.max(1, Math.floor((width - 56) / 74))));
  const x = (i) => 28 + ((width - 56) * i) / last;
  const floor = $derived(Math.max(0, Math.min(80, points[0].percent - 5)));
  const ceiling = $derived(Math.min(100, Math.max(floor + 20, points[last].percent + 5)));
  const y = (point) => 92 - ((point.percent - floor) / (ceiling - floor)) * 65;
  let line = $derived(points.map((p, i) => (i ? 'L' + x(i) + ' ' + y(p) : 'M28 ' + y(p))).join(' '));
  let date = $derived(
    new Intl.DateTimeFormat('en-US', {
      month: 'short',
      day: 'numeric',
      timeZone: timezone,
    }),
  );
</script>

<section class="coverage" aria-label="Fleet on desired version">
  <div class="between">
    <h2>Firmware on target</h2>
    {#if last}
      <span class="forecast-key">{draft ? 'Draft projection' : 'Forecast'}</span>
    {:else if fleet.total > fleet.without_target}
      <b class="number iris">{percent(points[0].percent)}</b>
    {/if}
  </div>
  {#if last}
    <svg width="100%" height="119" bind:clientWidth={width} aria-hidden="true">
      {#each [27, 59.5, 92] as height}
        <path d="M28 {height}H{width - 28}" stroke="var(--line)" />
      {/each}
      <path d={line} stroke="var(--iris)" stroke-width="2.5" stroke-dasharray="5 3" fill="none" />
      {#each Array(ticks + 1) as _, tick}
        {@const index = Math.round((tick * last) / ticks)}
        {@const point = points[index]}
        <circle
          cx={x(index)}
          cy={y(point)}
          r="4"
          stroke="var(--iris)"
          stroke-width="2.5"
          fill={index ? 'var(--card-bg)' : 'var(--iris)'}
        />
        <text x={x(index)} y={y(point) - 11} text-anchor="middle">{percent(point.percent)}</text>
        <text class="axis" x={x(index)} y="114" text-anchor="middle">
          {index ? date.format(point.start) : 'Now'}
        </text>
      {/each}
    </svg>
  {/if}
  <div class="between wrap totals">
    <span>{fleet.on_target} of {count(fleet.total, 'device')} on target</span>
    {#if fleet.without_target}
      <button class="iris" onclick={() => go(target.to)}>
        {fleet.without_target} without a target · {target.action} ›
      </button>
    {/if}
  </div>
  {#if last}
    <details>
      <summary class="between">Updates by window<span aria-hidden="true">⌄</span></summary>
      <small>Each window needs approval. Only eligible updates count toward the forecast.</small>
      <ol aria-label="Updates by window" start={offset + 1}>
        {#each points.slice(offset + 1, offset + pageSize + 1) as point, i}
          <li class="between">
            <span>{date.format(point.start)}</span>
            <span>+{nights[offset + i].count}</span>
            <b>{point.count} / {fleet.total} · {percent(point.percent)}</b>
          </li>
        {/each}
      </ol>
      {#if pages > 1}
        <div class="between">
          <button class="iris" disabled={page === 0} onclick={() => (selected = page - 1)}>
            ← Earlier
          </button>
          <span aria-live="polite">{page + 1} / {pages}</span>
          <button class="iris" disabled={page === pages - 1} onclick={() => (selected = page + 1)}>
            Later →
          </button>
        </div>
      {/if}
    </details>
  {/if}
</section>

<style>
  .totals {
    font-size: 14px;
    row-gap: 0;
    min-height: 44px;
  }
</style>
