<script>
  import { dismissOutside } from './dismiss';
  import { startLabel } from './work';
  import { armPlan } from './arming';
  import { api, time } from './api';
  let { plan = null, preview = null, stopped, refresh, label = 'Arm rollout' } = $props();
  let dialog = $state(),
    current = $state.raw(null),
    busy = $state(false),
    error = $state(''),
    notice = $state('');
  const schedule = $derived(preview?.window ?? (plan?.scheduled ? plan : null));
  const heading = $derived(
    schedule ? 'Arm — ' + startLabel(schedule, preview?.now_ms ?? plan?.now_ms) : label,
  );
  const expired = $derived(schedule && (preview?.now_ms ?? plan?.now_ms) >= schedule.cutoff_utc_ms);
  async function verifySelection(rollout) {
    const latest = await api('firmware/plan-preview');
    if (
      latest.rollout?.id !== rollout.id ||
      latest.rollout.plan_digest !== rollout.plan_digest ||
      latest.rollout.window_key !== rollout.window_key ||
      latest.rollout.armed ||
      latest.selection !== preview.selection ||
      latest.rollout.status === 'held' ||
      latest.window.cutoff_utc_ms !== preview.window.cutoff_utc_ms ||
      latest.window.start_utc_ms !== preview.window.start_utc_ms ||
      JSON.stringify(latest.curve) !== JSON.stringify(preview.curve) ||
      latest.window.window_key !== preview.window.window_key ||
      JSON.stringify(latest.groups) !== JSON.stringify(preview.groups)
    )
      throw Error('The plan changed. Review the updated plan before arming.');
  }
  async function prepare() {
    if (stopped !== false || busy || expired) return;
    busy = true;
    error = '';
    notice = '';
    try {
      if (preview) {
        const rollout = plan || (await api('firmware/rollouts/auto', {}));
        await verifySelection(rollout);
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
    if (stopped !== false || busy || expired) return;
    busy = true;
    error = '';
    try {
      if ((await api('config/stop')).stopped) throw Error('Global Stop is active.');
      if (preview) await verifySelection(current);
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

<button class="action" disabled={busy || stopped !== false || expired} onclick={prepare}>
  {heading}
</button>
{#if notice && stopped === false}<small aria-live="polite">{notice}</small>{/if}
{#if error && !dialog?.open}<p role="alert">{error}</p>{/if}
<dialog
  use:dismissOutside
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
      <h2>{heading}?</h2>
      <p>
        {current.id ? 'Rollout ' + current.id : 'Config job ' + current.job_id} · {current.window_key}
      </p>
      {#if preview}
        <b>
          {preview.curve.planned} of {preview.curve.order.length} eligible · {preview.window.timezone}
        </b>
        {#each preview.groups.filter((g) => !g.blocked_reason && g.planned_count > 0) as g}
          <p>{g.planned_count} × {g.model} · {g.running_version} → {g.target_version}</p>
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
