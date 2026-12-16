<script>
  import Load from './Load.svelte';
  import Settings from './Settings.svelte';
  import Targets from './Targets.svelte';
  import Upload from './Upload.svelte';
  import Plan from './Plan.svelte';
  import Progress from './Progress.svelte';
  import { api, go } from './api';
  let { admin, route, stopped, viewer } = $props();
  let vendor = $state(location.hash.split('/')[1]);
  let family = $state(location.hash.split('/')[2]);
  let revision = $state(0);
</script>

<div class="stack">
  {#if route === 'timing'}
    <Load load={() => api('settings')} label="settings">
      {#snippet children(data, refresh)}<Settings
          initial={data.settings}
          {route}
          {admin}
          {refresh}
        />{/snippet}
    </Load>
  {:else if !admin}
    <p class="card">An administrator can review firmware targets and rollout progress.</p>
    {#if !viewer}<Upload {admin} {stopped} />{/if}
  {:else if route === 'progress'}<Progress {stopped} />
  {:else}
    {#key revision}<Plan {stopped} expanded={route === 'review'} />{/key}
    {#if route === 'versions'}
      <Load load={() => api('firmware/releases')} label="firmware releases">
        {#snippet children(catalog, reload)}
          <Targets
            {catalog}
            bind:vendor
            bind:family
            refresh={() => {
              revision++;
              reload();
            }}
          />
          <Upload {catalog} {admin} {stopped} />
        {/snippet}
      </Load>
    {:else}<button class="iris" onclick={() => go('versions')}>Change firmware targets</button>{/if}
  {/if}
</div>
