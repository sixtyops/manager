<script>
  import Coverage from './Coverage.svelte';
  import Recovery from './Recovery.svelte';
  import Inventory from './Inventory.svelte';
  import Live from './Live.svelte';
  import Work from './Work.svelte';
  import Window from './Window.svelte';
  import Trend from './Trend.svelte';
  import Row from './Row.svelte';
  import { api, preview, go, flatten, count } from './api';
  import { fleetHealth, hasHold, nextAction, hasActivity, inWindow, firmwareSummary } from './overview';
  let { admin, stopped } = $props();
  let editor = $state();
  const loadFirmware = () =>
    Promise.all([api('firmware/overview'), preview()]).then(([data, plan]) => ({ data, plan }));
</script>

{#snippet drift()}
  <Live load={() => api('standards/drift?limit=1')} label="config status">
    {#snippet children(data)}
      <div class="surface">
        <Row
          title="Config drift"
          sub={data.summary.unknown ? data.summary.unknown + ' unknown' : ''}
          icon="drift"
          tag={count(data.summary.drift, 'field')}
          tone={data.summary.drift ? 'gold' : ''}
          to="drift"
        />
      </div>
    {/snippet}
  </Live>
{/snippet}

{#snippet fleet(health, sites, active)}
  <div class="between stats">
    <button onclick={() => go('fleet')}>{count(sites, 'site')} ›</button>
    {#if health.offlineCpes}
      <button onclick={() => go('offline-cpes')}>{count(health.offlineCpes, 'CPE')} offline ›</button>
    {/if}
    {#if health.offline}
      <button class:red={active} onclick={() => go('alerts')}>{health.outage} offline ›</button>
    {/if}
  </div>
{/snippet}

{#snippet updates(firmware, health)}
  {@const { data, plan, rollouts } = firmware}
  {@const step = nextAction(health, plan, rollouts, stopped, data.now_ms)}
  <Recovery compact>
    {#if step}
      <section class="next-step" aria-label="Next step">
        <div class="grow">
          <h2>{step.title}</h2>
          {#if step.detail}<small>{step.detail}</small>{/if}
        </div>
        {#if step.action}
          <button
            class="action"
            onclick={() => (step.to === 'add' ? editor.open('radio') : go(step.to))}
          >
            {step.action} <span aria-hidden="true">→</span>
          </button>
        {/if}
      </section>
    {:else}
      <Row title="Firmware updates" sub={firmwareSummary(plan?.groups)} icon="firmware" to="versions" />
    {/if}
  </Recovery>
{/snippet}

{#snippet priorities(firmware, health, nights, draft)}
  {#if firmware}
    <div class="surface">
      {#if firmware.plan?.fleet?.total}
        <Coverage
          fleet={firmware.plan.fleet}
          timezone={firmware.plan.window.timezone}
          {nights}
          {draft}
        />
      {/if}
      {#if !firmware.work}{@render updates(firmware, health)}{/if}
    </div>
  {/if}
  {@render drift()}
{/snippet}

{#snippet summary(firmware, nights, draft)}
  <Live load={() => api('topology')} label="fleet health">
    {#snippet children(topology, refreshFleet)}
      {@const health = fleetHealth(topology.sites.flatMap(flatten))}
      {#if admin}
        <Inventory bind:this={editor} sites={topology.sites} refresh={refreshFleet} {admin} />
      {/if}
      {@render priorities(firmware, health, nights, draft)}
      {@render fleet(
        health,
        topology.sites.length,
        firmware && inWindow(firmware.plan, firmware.data.now_ms),
      )}
    {/snippet}
    {#snippet fallback()}
      {@render priorities(firmware, null, nights, draft)}
    {/snippet}
  </Live>
{/snippet}

{#snippet dashboard(recent)}
  {@const work = recent?.work}
  {#if work}<Work {work} now={recent.now_ms} {stopped} />{/if}
  <Live load={loadFirmware} label="firmware status" fallback={summary}>
    {#snippet children(firmware, refresh)}
      {@const { data, plan } = firmware}
      {@const rollouts = recent?.rollouts ?? []}
      <Window
        {data}
        {plan}
        paused={!recent || stopped !== false || work?.status === 'held' || hasHold(plan, rollouts)}
        {refresh}
      >
        {#snippet children(nights)}
          {@render summary({ ...firmware, rollouts, work: work || !recent }, nights, false)}
        {/snippet}
      </Window>
      {#if hasActivity(data.hourly)}<Trend {data} />{/if}
    {/snippet}
  </Live>
{/snippet}

<div class="stack">
  {#if admin}
    <Live
      load={() => api('firmware/rollouts')}
      interval={5000}
      label="rollout status"
      fallback={dashboard}
    >
      {#snippet children(recent)}{@render dashboard(recent)}{/snippet}
    </Live>
  {:else}
    {@render summary(null, [], false)}
  {/if}
</div>
