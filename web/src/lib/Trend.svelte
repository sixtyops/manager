<script>
  import { clock } from './api';
  import { series } from './forecast';
  let { data } = $props();
  const metrics = ['Updates', 'Config fixes', 'Failures'];
  let days = $state(365),
    column = $state(1),
    compare = $state(true),
    point = $state(null);
  let current = $derived(series(data, days, column)),
    prior = $derived(series(data, days, column, true));
  let last = $derived(current.values.length - 1);
  let top = $derived(Math.max(1, ...current.values, ...(compare ? prior.values : [])));
  let width = $state(400);
  const x = (i) => 30 + ((width - 43) * i) / last;
  const y = (n) => 89 - (78 * n) / top;
  const path = (items) => items.map((n, i) => (i ? 'L' : 'M') + x(i) + ' ' + y(n)).join('');
  const value = (s) => (point == null ? s.total : s.values[point]);
  function date(i) {
    const d = new Date(current.start + i * current.step);
    return days === 1
      ? clock(d, 'UTC')
      : d.toLocaleDateString('en-US', { month: 'short', day: 'numeric', timeZone: 'UTC' });
  }
  function inspect(e) {
    const chart = e.currentTarget;
    if (e.type === 'pointerdown' && e.isPrimary) {
      chart.focus({ preventScroll: true });
      chart.setPointerCapture(e.pointerId);
    }
    if (chart.hasPointerCapture(e.pointerId))
      point = Math.min(
        last,
        Math.max(
          0,
          Math.round(((e.clientX - chart.getBoundingClientRect().left - 30) * last) / (width - 43)),
        ),
      );
  }
  function keydown(e) {
    const i = point ?? last;
    const actions = {
      ArrowLeft: i - 1,
      ArrowRight: i + 1,
      ArrowDown: i - 1,
      ArrowUp: i + 1,
      Home: 0,
      End: last,
      Escape: null,
    };
    if (Object.hasOwn(actions, e.key)) {
      e.preventDefault();
      point = e.key === 'Escape' ? null : Math.max(0, Math.min(last, actions[e.key]));
    }
  }
</script>

<section class="card stack" aria-label="Activity">
  <div class="between choices">
    {#each metrics as label, i}<button
        aria-pressed={column === i + 1}
        onclick={() => {
          column = i + 1;
          point = null;
        }}
      >
        {label}
      </button>{/each}
  </div>
  <div class="between">
    <b class="number">{value(current).toLocaleString()}</b>
    <small>{point === null ? 'Total' : date(point) + ' UTC'}</small>
    {#if compare}<span class="prior">{value(prior).toLocaleString()} last year</span>{/if}
  </div>
  {#if current.total || (compare && prior.total)}
    <div
      class="chart"
      role="slider"
      tabindex="0"
      aria-label="{metrics[column - 1]} history"
      aria-valuemin="0"
      aria-valuemax={last}
      aria-valuenow={point ?? last}
      aria-valuetext="{date(point ?? last)} UTC · {current.values[point ?? last]}"
      bind:clientWidth={width}
      onpointerdown={inspect}
      onpointermove={inspect}
      onpointercancel={() => (point = null)}
      onblur={() => (point = null)}
      onkeydown={keydown}
    >
      <svg viewBox="0 0 {width} 118" aria-hidden="true">
        <defs>
          <linearGradient id="shade" x1="0" y1="0" x2="0" y2="1">
            <stop offset="0" stop-color="currentColor" stop-opacity=".22" /><stop
              offset="1"
              stop-color="currentColor"
              stop-opacity=".02"
            />
          </linearGradient>
        </defs>
        {#each [0, top] as n}<path d="M30 {y(n)}H{width - 13}" stroke="var(--line)" /><text
            x="0"
            y={y(n) + 4}
          >
            {n}
          </text>{/each}
        {#each [0, Math.round(last / 2), last] as i}<text
            x={x(i)}
            y="109"
            text-anchor={i === 0 ? 'start' : i === last ? 'end' : 'middle'}
          >
            {date(i)}
          </text>{/each}
        <path d="{path(current.values)}V89H30Z" fill="url(#shade)" />
        {#if compare}<path
            d={path(prior.values)}
            fill="none"
            stroke="var(--prior)"
            stroke-width="2"
            stroke-dasharray="5 4"
          />{/if}
        <path d={path(current.values)} fill="none" stroke="currentColor" stroke-width="2" />
        <circle cx={x(point ?? last)} cy={y(current.values[point ?? last])} r="4" fill="currentColor" />
      </svg>
    </div>
  {:else}<p>No recorded activity in this period.</p>{/if}
  <div class="between choices wrap">
    {#each [[1, '24H'], [7, '7D'], [30, '30D'], [90, '90D'], [365, '1Y']] as [n, name]}<button
        aria-pressed={days === n}
        onclick={() => {
          days = n;
          point = null;
        }}
      >
        {name}
      </button>{/each}
    <label class="row prior"><input type="checkbox" bind:checked={compare} />Last year</label>
  </div>
</section>
