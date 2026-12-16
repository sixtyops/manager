<script>
  import { api, time, flatten } from './api';
  import { grantFor } from './releases';
  import Live from './Live.svelte';
  import Confirm from './Confirm.svelte';
  import Arm from './Arm.svelte';
  let { stopped } = $props();
  const selected = Number(location.hash.split('/')[1]);
  let inspect = $state(selected || null),
    dialog,
    notice = $state('');
  const resumeKeys = new Map();
  const load = () => Promise.all([api('firmware/rollouts'), api('arming/grants')]);
  function change(r, action, refresh) {
    const detail = {
      Step: 'Start the next eligible device. The first failure stops the queue.',
      Resume: 'Manager checks the failed device first. A failed window stays closed.',
      Cancel: 'Stop all remaining work permanently. Updated radios keep their firmware.',
    };
    dialog.ask(
      action + ' rollout ' + r.id + '?',
      detail[action],
      action + ' rollout',
      async () => {
        if (action === 'Step') await api(`firmware/rollouts/${r.id}/step`, {});
        if (action === 'Cancel') await api(`firmware/rollouts/${r.id}/cancel`, {});
        if (action === 'Resume') {
          if (!resumeKeys.has(r.id)) resumeKeys.set(r.id, crypto.randomUUID());
          await api(`firmware/rollouts/${r.id}/resume`, { resume_key: resumeKeys.get(r.id) });
          resumeKeys.delete(r.id);
        }
        notice = action + ' accepted for rollout ' + r.id + '.';
        await refresh();
      },
      action === 'Cancel',
    );
  }
</script>

{#if notice}<p aria-live="polite">{notice}</p>{/if}
<Live {load} label="rollouts" interval={6000}>
  {#snippet children([data, grants], refresh)}
    <div class="between">
      <h2>Recent rollouts</h2>
      <button class="iris" onclick={refresh}>Refresh</button>
    </div>
    {#each data.rollouts.toSorted((a, b) => Number(b.id === selected) - Number(a.id === selected)) as r (r.id)}
      {@const active = ['held', 'running', 'queued'].includes(r.status)}
      {@const grant = grantFor(grants, r)}
      <section class="card stack">
        <div class="between">
          <b>Rollout {r.id} · {r.status}</b>
          <button
            class="iris"
            aria-expanded={inspect === r.id}
            onclick={() => (inspect = inspect === r.id ? null : r.id)}
          >
            Inspect
          </button>
        </div>
        <small>{r.scheduled ? 'Scheduled' : 'Manual'} · {time(r.created_at)}</small>
        {#if r.cutoff_utc_ms}<small>Cutoff {time(r.cutoff_utc_ms)}</small>{/if}
        {#if r.held_reason}<p class="gold">{r.held_reason}</p>{/if}
        {#if grant && active}<b>Armed · Grant expires {time(grant.expires_at)}</b>{/if}
        {#if inspect === r.id}
          <Live
            load={() => Promise.all([api(`firmware/rollouts/${r.id}`), api('topology')])}
            label="rollout details"
            interval={6000}
          >
            {#snippet children([full, topology], reload)}
              {@const devices = topology.sites.flatMap(flatten)}
              <small>Plan digest · {full.plan_digest}</small>
              <p>Window · {full.window_key}</p>
              {#each full.members as m}
                <p>
                  {m.position + 1}. {m.kind} · {devices.find((d) => d.id === m.device_id)?.ip ||
                    m.device_id} ·
                  {m.status}
                </p>
              {/each}
              {#if active && !grant && r.status !== 'held'}<Arm
                  plan={{ ...full, now_ms: data.now_ms }}
                  {stopped}
                  {refresh}
                />{/if}
            {/snippet}
          </Live>
        {/if}
        {#if active}
          <div class="between">
            {#if r.status === 'held' && r.held_reason === 'cutoff'}
              <p>The window closed. Review the next plan.</p>
            {:else if r.status === 'held'}<button
                class="iris"
                disabled={stopped !== false}
                onclick={() => change(r, 'Resume', refresh)}
              >
                Resume
              </button>
            {:else if !r.scheduled}<button
                class="iris"
                disabled={stopped !== false || !grant}
                onclick={() => change(r, 'Step', refresh)}
              >
                Step
              </button>{/if}
            <button class="red" onclick={() => change(r, 'Cancel', refresh)}>Cancel rollout</button>
          </div>
        {/if}
      </section>
    {:else}<p>No firmware rollouts yet.</p>{/each}
  {/snippet}
</Live>
<Confirm bind:this={dialog} />
