<script>
  import Load from './Load.svelte';
  import Settings from './Settings.svelte';
  import Targets from './Targets.svelte';
  import Row from './Row.svelte';
  import { api, time, preview, count } from './api';
  let { admin, route, stopped } = $props();
  let inspect = $state(null);
</script>

<div class="stack">
  {#if route === 'timing' || route === 'rules'}
    <Load load={() => api('settings')} label="settings">
      {#snippet children(data, refresh)}
        <Settings initial={data.settings} {route} {admin} {refresh} />
      {/snippet}
    </Load>
  {:else if !admin}
    <p class="card">An administrator can review firmware targets and rollout progress.</p>
  {:else if route === 'versions'}
    <div class="surface">
      <Row title="Review plan" sub="Next automatic rollout" icon="progress" to="review" />
    </div>
    <Load load={() => api('firmware/releases')} label="firmware releases">
      {#snippet children(data, refresh)}<Targets catalog={data} {refresh} />{/snippet}
    </Load>
  {:else if route === 'review'}
    <Load load={preview} label="plan">
      {#snippet children(plan, refresh)}
        {#if !plan?.window.enabled}
          <div class="surface">
            <Row
              title={plan ? 'Schedule off' : 'Check schedule'}
              sub="Open maintenance window"
              icon="timing"
              to="timing"
            />
          </div>
        {:else}
          <section class="card stack">
            <div class="between">
              <h2>{plan.rollout?.armed ? 'Armed' : 'Not armed'}</h2>
              <button class="iris" onclick={refresh}>Refresh</button>
            </div>
            {#if stopped !== false}<p class="red">
                {stopped ? 'Global Stop active' : 'Stop state unknown'}
              </p>{/if}
            <p>Start · {time(plan.window.start_utc_ms)}</p>
            <p>Cutoff · {time(plan.window.cutoff_utc_ms)}</p>
            <small>Times use your browser time zone.</small>
            {#if plan.rollout}
              <p>Rollout {plan.rollout.id} · {plan.rollout.status}</p>
              <small>Plan digest · {plan.rollout.plan_digest}</small>
            {/if}
          </section>
        {/if}
        {#if plan}
          <div class="surface">
            {#each plan.groups as group}
              <div class="item">
                <b>
                  {group.vendor}
                  {group.model || group.family} · {count(group.device_count, 'device')} · {group.kind.toUpperCase()}
                </b>
                <small>
                  {group.running_version || 'Unknown'} → {group.target_version || 'No target'}
                </small>
                {#if group.canary}<p>First group · One device at a time</p>{/if}
                {#if group.blocked_reason}<p class="gold">{group.blocked_reason}</p>{/if}
              </div>
            {:else}<p class="inset">No devices need this update.</p>{/each}
          </div>
        {/if}
      {/snippet}
    </Load>
  {:else}
    <Load load={() => api('firmware/rollouts')} label="rollouts">
      {#snippet children(data, refresh)}
        <div class="between">
          <h2>Recent rollouts</h2>
          <button class="iris" onclick={refresh}>Refresh</button>
        </div>
        {#each data.rollouts as r}
          <section class="card stack">
            <div class="between">
              <b>Rollout {r.id} · {r.status}</b><button
                class="iris"
                aria-expanded={inspect === r.id}
                onclick={() => (inspect = inspect === r.id ? null : r.id)}
              >
                Inspect
              </button>
            </div>
            <small>{r.scheduled ? 'Scheduled' : 'Manual'} · {time(r.created_at)}</small>
            {#if r.held_reason}<p class="gold">{r.held_reason}</p>{/if}
            {#if inspect === r.id}
              <Load load={() => api('firmware/rollouts/' + r.id)} label="devices">
                {#snippet children(full)}
                  {#each full.members as m}<p>
                      {m.position}. {m.kind}
                      {m.device_id} · {m.status}
                    </p>{:else}<p>No radios in this rollout.</p>{/each}
                {/snippet}
              </Load>
            {/if}
          </section>
        {:else}<p>No firmware rollouts yet.</p>{/each}
      {/snippet}
    </Load>
  {/if}
  {#if !['rules', 'timing'].includes(route)}<a href="/#firmware">
      Upload, approve or arm in current console →
    </a>{/if}
</div>
