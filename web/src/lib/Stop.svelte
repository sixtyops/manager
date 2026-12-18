<script>
  import { dismissOutside } from './dismiss';
  import { onMount } from 'svelte';
  import { api } from './api';
  let { admin, stopped = $bindable() } = $props();
  let dialog,
    reason = $state(''),
    error = $state(''),
    pending = $state(false),
    target = $state(false),
    detail = $state('');
  let request = 0;
  async function read() {
    if (pending || dialog?.open) return;
    const id = ++request;
    try {
      const state = await api('config/stop');
      if (id !== request) return;
      stopped = state.stopped;
      detail = state.reason;
      error = '';
    } catch (e) {
      if (id === request) {
        stopped = null;
        error = e.message;
      }
    }
  }
  onMount(() => {
    read();
    const timer = setInterval(read, 15000);
    return () => clearInterval(timer);
  });
  function open() {
    request++;
    target = !stopped;
    reason = '';
    error = '';
    dialog.showModal();
  }
  async function submit(e) {
    e.preventDefault();
    if (!reason.trim() || pending || stopped === null) return;
    pending = true;
    error = '';
    try {
      const state = await api('config/stop', { stopped: target, reason: reason.trim() });
      stopped = state.stopped;
      detail = state.reason;
      dialog.close();
    } catch (e) {
      stopped = null;
      error = e.message + ' Close this dialog to check the current stop state.';
    } finally {
      pending = false;
    }
  }
</script>

{#if stopped === null}
  {#if error}<button class="red" onclick={read}>Stop unknown · Retry</button>{:else}<span role="status">
      Checking stop…
    </span>{/if}
{:else if admin}
  <button class={stopped ? 'action' : 'danger'} onclick={open}>
    {stopped ? 'Resume operations' : 'Global Stop'}
  </button>
{:else}<span>{stopped ? 'Global Stop active' : 'Stop clear'}</span>{/if}
{#if stopped}<div class="banner" role="alert">
    Global Stop active · {detail || 'New work is blocked.'}
  </div>{/if}
<dialog
  use:dismissOutside
  bind:this={dialog}
  aria-labelledby="stop-title"
  oncancel={(e) => {
    if (pending) e.preventDefault();
  }}
  onclose={read}
>
  <form class="stack" onsubmit={submit}>
    <h2 id="stop-title">{target ? 'Activate Global Stop?' : 'Resume operations?'}</h2>
    <p>
      {target
        ? 'Block new fleet writes and revoke grants. Active recovery can finish.'
        : 'Clear Global Stop. Previous grants stay revoked. Arm work again before it can run.'}
    </p>
    <label>Reason<input required maxlength="200" bind:value={reason} /></label>
    {#if error}<p role="alert">{error}</p>{/if}
    <div class="pair">
      <button type="button" disabled={pending} onclick={() => dialog.close()}>Cancel</button>
      <button
        class={target ? 'danger' : 'action'}
        disabled={!reason.trim() || pending || stopped === null}
      >
        {target ? 'Activate Global Stop' : 'Resume operations'}
      </button>
    </div>
  </form>
</dialog>
