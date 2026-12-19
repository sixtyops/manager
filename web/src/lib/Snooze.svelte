<script>
  import { dismissOutside } from './dismiss';
  import { api } from './api';
  import { snoozeLabel } from './fleet';
  import Icon from './Icon.svelte';

  let { item, scope, admin, refresh, icon = false, badge = true } = $props();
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
  {#if badge}<span class="snooze" title={label} aria-label={label} role="status">Snoozed</span>{/if}
  {#if admin}
    <button
      type="button"
      class={icon ? 'iris icon-button snooze-button active' : 'iris'}
      disabled={busy}
      title={icon ? label + ' — resume now' : undefined}
      aria-label={'Resume now for ' + name}
      onclick={(e) => {
        e.stopPropagation();
        save();
      }}
    >
      {#if icon}<Icon name="resume" />{:else}Resume now{/if}
    </button>
    {#if error}<span role="alert">{error}</span>{/if}
  {/if}
{:else if admin}
  <button
    type="button"
    class={icon ? 'iris icon-button snooze-button' : 'iris'}
    title={icon ? 'Snooze updates' : undefined}
    aria-label={'Snooze updates for ' + name}
    onclick={(e) => {
      e.stopPropagation();
      reason = '';
      error = '';
      dialog.showModal();
    }}
  >
    {#if icon}<Icon name="snooze" />{:else}Snooze updates{/if}
  </button>
  <dialog
  use:dismissOutside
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
          ? 'for every device at this site'
          : item.role === 'ap'
            ? 'for this AP and its CPEs'
            : 'for this device only'}.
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
  .snooze-button {
    justify-content: center;
    width: 44px;
    flex: none;
  }
  .snooze-button.active {
    color: var(--warning-text);
  }
  .snooze {
    font-size: 12px;
    padding: 1px 5px;
    border-radius: 6px;
    background: var(--warning-bg);
    color: var(--warning-text);
  }
</style>
