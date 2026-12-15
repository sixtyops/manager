<script>
  import { armPlan } from './arming';
  import { api, time } from './api';
  let { plan = null, preview = null, stopped, refresh, label = 'Arm rollout' } = $props();
  let dialog = $state(),
    current = $state.raw(null),
    busy = $state(false),
    error = $state(''),
    notice = $state('');
  async function prepare() {
    if (stopped !== false || busy) return;
    busy = true;
    error = '';
    notice = '';
    try {
      if (preview) {
        const rollout = plan || (await api('firmware/rollouts/auto', {}));
        const latest = await api('firmware/plan-preview');
        if (
          latest.rollout?.id !== rollout.id ||
          latest.rollout.plan_digest !== rollout.plan_digest ||
          latest.rollout.window_key !== rollout.window_key ||
          latest.rollout.armed ||
          latest.window.window_key !== preview.window.window_key ||
          JSON.stringify(latest.groups) !== JSON.stringify(preview.groups)
        )
          throw Error('The plan changed. Review the updated plan before arming.');
        current = rollout;
      } else current = plan;
      dialog.showModal();
    } catch (e) {
      error = e.message;
      await refresh();
    } finally {
      busy = false;
    }
  }
  async function arm() {
    if (stopped !== false || busy) return;
    busy = true;
    error = '';
    try {
      if ((await api('config/stop')).stopped) throw Error('Global Stop is active.');
      const grant = await armPlan(current);
      notice = 'Armed · Grant expires ' + time(grant.expires_at);
      dialog.close();
      await refresh();
    } catch (e) {
      error = e.message;
    } finally {
      busy = false;
    }
  }
</script>

<button class="action" disabled={busy || stopped !== false} onclick={prepare}>{label}</button>
{#if notice && stopped === false}<small aria-live="polite">{notice}</small>{/if}
{#if error && !dialog?.open}<p role="alert">{error}</p>{/if}
<dialog
  bind:this={dialog}
  aria-label="Confirm arming"
  oncancel={(e) => {
    if (busy) e.preventDefault();
  }}
  onclose={() => {
    error = '';
    if (!busy) refresh();
  }}
>
  {#if current}
    <div class="stack">
      <h2>{label}?</h2>
      <p>
        {current.id ? 'Rollout ' + current.id : 'Config job ' + current.job_id} · {current.window_key}
      </p>
      {#if preview}
        {#each preview.groups.filter((g) => !g.blocked_reason) as g}
          <p>{g.device_count} × {g.model} · {g.running_version} → {g.target_version}</p>
        {/each}
      {:else if current.members}
        <p>{current.members.length} radios</p>
      {/if}
      <small>Plan digest · {current.plan_digest}</small>
      <p>Use your registered key to authorize this plan for this window.</p>
      {#if stopped !== false}<p class="red">Arming blocked. Check Global Stop.</p>{/if}
      {#if error}<p role="alert">{error}</p>{/if}
      <div class="pair">
        <button disabled={busy} onclick={() => dialog.close()}>Back</button><button
          disabled={busy || stopped !== false || !!error}
          class="action"
          onclick={arm}
        >
          Verify and arm
        </button>
      </div>
    </div>
  {/if}
</dialog>
