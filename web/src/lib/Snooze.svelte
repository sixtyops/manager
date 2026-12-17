<script>
  import { api } from './api';
  import { snoozeLabel } from './fleet';

  let { item, scope, admin, refresh } = $props();
  let dialog = $state(),
    reason = $state(''),
    busy = $state(false),
    error = $state('');
  const name = $derived(item.name || item.ip);
  const label = $derived(snoozeLabel(item));

  async function save(days) {
    if (busy) return;
    busy = true;
    error = '';
    try {
      const path = `${scope}/${item.id}/firmware-snooze`;
      if (days) await api(path, { days, reason: reason.trim() || undefined });
      else await api(path, undefined, 'DELETE');
      dialog?.close();
      await refresh();
    } catch (e) {
      error = e.message;
    } finally {
      busy = false;
    }
  }
</script>

{#if label}
  <span class="snooze" title={label} aria-label={label} role="status">Snoozed</span>
  {#if admin}
    <button
      type="button"
      class="iris"
      disabled={busy}
      aria-label={'Resume now for ' + name}
      onclick={() => save()}
    >
      Resume now
    </button>
    {#if error}<span role="alert">{error}</span>{/if}
  {/if}
{:else if admin}
  <button
    type="button"
    class="iris"
    aria-label={'Snooze updates for ' + name}
    onclick={() => {
      reason = '';
      error = '';
      dialog.showModal();
    }}
  >
    Snooze updates
  </button>
  <dialog
    bind:this={dialog}
    aria-label={'Snooze updates for ' + name}
    oncancel={(e) => {
      if (busy) e.preventDefault();
    }}
  >
    <div class="stack">
      <h2>Snooze updates for {name}</h2>
      <p>
        Pause scheduled firmware updates {scope === 'sites'
          ? 'at this site'
          : item.role === 'ap'
            ? 'for this AP and its CPEs'
            : 'for this device'}.
      </p>
      <label>Reason (optional)<input maxlength="120" bind:value={reason} disabled={busy} /></label>
      {#if error}<p role="alert">{error}</p>{/if}
      <div class="row">
        {#each [7, 14, 30] as days}
          <button type="button" class="action grow" disabled={busy} onclick={() => save(days)}>
            {days}d
          </button>
        {/each}
      </div>
      <button type="button" disabled={busy} onclick={() => dialog.close()}>Cancel</button>
    </div>
  </dialog>
{/if}

<style>
  .snooze {
    font-size: 12px;
    padding: 1px 5px;
    border-radius: 6px;
    background: var(--warning-bg);
    color: var(--warning-text);
  }
</style>
