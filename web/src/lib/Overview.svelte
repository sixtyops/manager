<script>
  import Recovery from './Recovery.svelte';
  import Live from './Live.svelte';
  import Window from './Window.svelte';
  import Trend from './Trend.svelte';
  import Row from './Row.svelte';
  import { api, preview, go, flatten, count } from './api';
  let { admin, stopped } = $props();
</script>

<div class="stack">
  {#if admin}<Recovery compact />{/if}
  <Live load={() => api('topology')} label="fleet health">
    {#snippet children(topology)}
      {@const devices = topology.sites.flatMap(flatten)}
      {@const offline = devices.filter((d) => d.status === 'offline').length}
      <div class="between stats">
        <button onclick={() => go('fleet')}>{count(topology.sites.length, 'site')}</button>
        <button onclick={() => go('fleet')}>
          {count(
            devices.filter((d) => d.role === 'cpe' && d.status === 'online').length,
            'connected CPE',
          )}
        </button>
        <button class:red={offline > 0} onclick={() => go('alerts')}>{offline} offline ›</button>
      </div>
    {/snippet}
  </Live>
  {#if admin}
    <Live load={() => Promise.all([api('firmware/overview'), preview()])} label="maintenance schedule">
      {#snippet children([data, plan], refresh)}
        <Window {data} {plan} {stopped} {refresh} />
        <Trend {data} />
      {/snippet}
    </Live>
  {/if}
  <Live load={() => api('standards/drift?limit=1')} label="config status">
    {#snippet children(data)}
      <div class="surface">
        <Row
          title="Config drift"
          sub="{data.summary.unknown} unknown"
          icon="drift"
          tag={count(data.summary.drift, 'field')}
          tone={data.summary.drift ? 'gold' : ''}
          to="drift"
        />
      </div>
    {/snippet}
  </Live>
  {#if admin}<button class="action" onclick={() => go('review')}>Review plan →</button>{/if}
</div>
